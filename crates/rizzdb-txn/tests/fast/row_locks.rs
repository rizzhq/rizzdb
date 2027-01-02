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
        name: rizzdb_core::ObjectName::in_public(name),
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
        ro.lock_row(tid, ids[0], LockMode::Share, LockWait::Wait),
        Err(Error::ReadOnlyTransaction)
    );
    drop(ro);

    // Multiple Shared holders coexist; Exclusive NOWAIT fails with 55P03; SKIP LOCKED skips.
    let s1 = e.begin();
    let s2 = e.begin();
    assert_eq!(
        s1.lock_row(tid, ids[0], LockMode::Share, LockWait::Wait),
        Ok(LockOutcome::Acquired)
    );
    assert_eq!(
        s2.lock_row(tid, ids[0], LockMode::Share, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );

    let x = e.begin();
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Update, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Update, LockWait::SkipLocked),
        Ok(LockOutcome::Skipped)
    );
    assert_eq!(
        x.lock_row(tid, ids[1], LockMode::Update, LockWait::SkipLocked),
        Ok(LockOutcome::Acquired)
    );

    // Releasing both shared locks allows Exclusive acquisition.
    drop(s1);
    drop(s2);
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Update, LockWait::NoWait),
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
        stale.lock_row(tid, ids[0], LockMode::Update, LockWait::SkipLocked),
        Ok(LockOutcome::Skipped)
    );
    assert_eq!(
        stale.lock_row(tid, ids[1], LockMode::Update, LockWait::SkipLocked),
        Ok(LockOutcome::Acquired)
    );
    assert!(matches!(
        stale.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait),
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
        holder.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait),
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
        tx.lock_row(tid, id0, LockMode::Update, LockWait::Wait)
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
            tx.lock_row(tid, r0, LockMode::Update, LockWait::Wait)
                .unwrap();
            b1.wait();
            tx.lock_row(tid, r1, LockMode::Update, LockWait::Wait)
        });
        let h2 = std::thread::spawn(move || {
            let tx = e2.session().begin().unwrap();
            tx.lock_row(tid, r1, LockMode::Update, LockWait::Wait)
                .unwrap();
            b2.wait();
            tx.lock_row(tid, r0, LockMode::Update, LockWait::Wait)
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
                tx.lock_row(tid, hold, LockMode::Update, LockWait::Wait)
                    .unwrap();
                bi.wait();
                tx.lock_row(tid, want, LockMode::Update, LockWait::Wait)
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
    tx.lock_row(tid, ids[0], LockMode::Share, LockWait::Wait)
        .unwrap();
    tx.lock_row(tid, ids[0], LockMode::Update, LockWait::NoWait)
        .unwrap();

    // Rolling back to a savepoint retains locks acquired after the savepoint (ADR-0082).
    let sp = tx.savepoint();
    tx.lock_row(tid, ids[1], LockMode::Update, LockWait::Wait)
        .unwrap();
    tx.rollback_to(sp);

    let other = e.begin();
    assert_eq!(
        other.lock_row(tid, ids[1], LockMode::Update, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );
    drop(tx);
    assert_eq!(
        other.lock_row(tid, ids[1], LockMode::Update, LockWait::NoWait),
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
        big.lock_row(tid, id, LockMode::Update, LockWait::Wait)
            .unwrap();
    }

    // Even an untouched row (ids[5]) is now blocked by the escalated table lock!
    let other = e.begin();
    assert_eq!(
        other.lock_row(tid, ids[5], LockMode::Update, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );

    // Dropping `big` releases the escalated table lock.
    drop(big);
    assert_eq!(
        other.lock_row(tid, ids[5], LockMode::Update, LockWait::NoWait),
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
        holder.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait),
        Ok(LockOutcome::Acquired)
    );

    let mut waiter = e.session().begin().unwrap();
    waiter.set_lock_timeout(Some(Duration::from_millis(50)));
    let res = waiter.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait);
    assert_eq!(res, Err(Error::LockNotAvailable { table: tid }));
    assert!(
        clock.advances.load(Ordering::Acquire) >= 3,
        "expected >= 3 synchronous before_wait advances before 50 ms timeout"
    );
    drop(holder);
}

#[test]
fn eight_sessions_hot_row_update_zero_spurious_deadlocks() {
    let vfs = Arc::new(SimVfs::new(9107));
    let e = Arc::new(Engine::create(vfs, EngineConfig::default()).unwrap());
    let (tid, _) = e.create_table(kv_table("sp")).unwrap();
    let ids = seed_rows(&e, tid, 1);
    let r0 = ids[0];

    let sessions = 8usize;
    let ops_per_session = 40usize;
    let barrier = Arc::new(Barrier::new(sessions));
    let mut handles = Vec::new();
    for _ in 0..sessions {
        let e = Arc::clone(&e);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..ops_per_session {
                let mut tx = e.session().begin().unwrap();
                loop {
                    match tx.lock_row(tid, r0, LockMode::Update, LockWait::Wait) {
                        Ok(LockOutcome::Acquired) => {
                            let cur = tx.get(tid, r0).unwrap().unwrap();
                            let Value::Int64(n) = cur.values()[1] else {
                                unreachable!()
                            };
                            tx.update(
                                tid,
                                r0,
                                Row::new(vec![Value::Int64(0), Value::Int64(n + 1)]),
                            )
                            .unwrap();
                            tx.commit().unwrap();
                            break;
                        }
                        Err(Error::WriteConflict { .. }) => {
                            tx.rollback_to_fresh_snapshot().unwrap();
                        }
                        Err(Error::DeadlockDetected) => {
                            panic!("spurious 40P01 deadlock on single-row contention");
                        }
                        other => panic!("unexpected lock_row outcome: {other:?}"),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let final_row = e.begin_read_only().get(tid, r0).unwrap().unwrap();
    assert_eq!(
        final_row.values()[1],
        Value::Int64((sessions * ops_per_session) as i64)
    );
}

#[test]
fn rollback_to_fresh_snapshot_clears_delete_preimages_and_changes_txn_id() {
    let vfs = Arc::new(SimVfs::new(9108));
    let e = Arc::new(Engine::create(vfs, EngineConfig::default()).unwrap());
    let (tid, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("sdp"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "tag".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "v".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (bm, _) = e.create_index("sdp_bm", tid, ColumnId::new(1)).unwrap();

    let (r1, r2, r3) = {
        let mut tx = e.begin();
        let r1 = tx
            .insert(
                tid,
                Row::new(vec![Value::Int64(1), Value::text("a"), Value::Int64(0)]),
            )
            .unwrap();
        let r2 = tx
            .insert(
                tid,
                Row::new(vec![Value::Int64(2), Value::text("a"), Value::Int64(0)]),
            )
            .unwrap();
        let r3 = tx
            .insert(
                tid,
                Row::new(vec![Value::Int64(3), Value::text("b"), Value::Int64(0)]),
            )
            .unwrap();
        tx.commit().unwrap();
        (r1, r2, r3)
    };

    // Exact TXN-stale-delete-preimage schedule:
    // 1. T deletes r1 (caches delete_preimages[(tid, r1)] with tag='a') and hits conflict on r2.
    let mut w1 = e.begin();
    w1.update(
        tid,
        r2,
        Row::new(vec![Value::Int64(2), Value::text("a"), Value::Int64(1)]),
    )
    .unwrap();
    w1.commit().unwrap();

    let mut t = e.begin();
    let old_txn_id = t.txn_id();
    // T first deletes r1 at its old snapshot (caching pre-image tag='a'), then retries via
    // rollback_to_fresh_snapshot while W3 updates r1 from tag='a' to tag='b' and commits!
    t.delete(tid, r1).unwrap();
    let mut w3 = e.begin();
    t.rollback_to_fresh_snapshot().unwrap();
    assert_ne!(
        t.txn_id(),
        old_txn_id,
        "rollback_to_fresh_snapshot must allocate a fresh TxnId"
    );
    w3.update(
        tid,
        r1,
        Row::new(vec![Value::Int64(1), Value::text("b"), Value::Int64(0)]),
    )
    .unwrap();
    w3.commit().unwrap();

    // Retry T on fresh snapshot seeing r1 with tag='b'; T updates r1 then deletes r1 and commits.
    t.rollback_to_fresh_snapshot().unwrap();
    t.delete(tid, r2).unwrap();
    t.update(
        tid,
        r1,
        Row::new(vec![Value::Int64(1), Value::text("b"), Value::Int64(5)]),
    )
    .unwrap();
    t.delete(tid, r1).unwrap();
    t.commit().unwrap();

    let ro = e.begin_read_only();
    let bm_a = ro.index_lookup(bm, &Value::text("a")).unwrap();
    let bm_b = ro.index_lookup(bm, &Value::text("b")).unwrap();
    let scan_b: Vec<_> = ro
        .scan(tid)
        .unwrap()
        .into_iter()
        .filter(|(_, r)| r.values()[1] == Value::text("b"))
        .collect();
    assert!(bm_a.is_empty(), "tag='a' must be empty in bitmap: {bm_a:?}");
    assert_eq!(bm_b.len(), 1);
    assert_eq!(bm_b[0].0, r3);
    assert_eq!(bm_b, scan_b);
}

#[test]
fn shared_escalated_table_re_escalates_and_mixed_rows_keep_exclusivity() {
    let vfs = Arc::new(SimVfs::new(9109));
    let cfg = EngineConfig {
        max_row_locks_per_transaction: 2,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 5);

    // Case 1: Escalate to table Shared, then request Exclusive -> must re-escalate table to Exclusive.
    {
        let tx = e.begin();
        for &id in &ids[0..3] {
            tx.lock_row(tid, id, LockMode::Share, LockWait::Wait)
                .unwrap();
        }
        // Another txn can still take Shared on untouched row ids[4], but NOT Exclusive.
        let other = e.begin();
        assert_eq!(
            other.lock_row(tid, ids[4], LockMode::Share, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );
        drop(other);

        // Now tx requests Exclusive on ids[0]: must re-escalate table Shared -> table Exclusive.
        tx.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait)
            .unwrap();
        let blocked = e.begin();
        assert_eq!(
            blocked.lock_row(tid, ids[4], LockMode::Share, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid }),
            "re-escalated table Exclusive must block Shared on untouched rows"
        );
        drop(tx);
        assert_eq!(
            blocked.lock_row(tid, ids[4], LockMode::Share, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );
    }

    // Case 2: Hold row 0 Exclusive + row 1 Shared, then lock row 2 Shared (reaches limit 2) ->
    // must escalate to table Exclusive (NOT Shared) so row 0 never loses exclusivity!
    {
        let tx = e.begin();
        tx.lock_row(tid, ids[0], LockMode::Update, LockWait::Wait)
            .unwrap();
        tx.lock_row(tid, ids[1], LockMode::Share, LockWait::Wait)
            .unwrap();
        tx.lock_row(tid, ids[2], LockMode::Share, LockWait::Wait)
            .unwrap();

        let other = e.begin();
        assert_eq!(
            other.lock_row(tid, ids[0], LockMode::Share, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid }),
            "escalating mixed Exclusive+Shared rows must not downgrade row 0 to Shared"
        );
        assert_eq!(
            other.lock_row(tid, ids[4], LockMode::Share, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid })
        );
        drop(tx);
    }
}

#[test]
fn upgrade_timeout_preserves_preexisting_shared_lock() {
    let clock = SimClock::new();
    let cfg = EngineConfig {
        clock: clock.clone(),
        ..EngineConfig::default()
    };
    let vfs = Arc::new(SimVfs::new(9110));
    let e = Arc::new(Engine::create(vfs, cfg).unwrap());
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 1);
    let r0 = ids[0];

    let mut t1 = e.session().begin().unwrap();
    let t2 = e.begin();
    t1.lock_row(tid, r0, LockMode::Share, LockWait::NoWait)
        .unwrap();
    t2.lock_row(tid, r0, LockMode::Share, LockWait::NoWait)
        .unwrap();

    let started = Arc::new(Barrier::new(2));
    let started2 = Arc::clone(&started);
    t1.set_lock_timeout(Some(Duration::from_millis(50)));
    let h = std::thread::spawn(move || {
        started2.wait();
        let res = t1.lock_row(tid, r0, LockMode::Update, LockWait::Wait);
        (t1, res)
    });

    started.wait();
    while !h.is_finished() {
        clock.advance(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(2));
    }
    let (t1, upg_res) = h.join().unwrap();
    assert_eq!(upg_res, Err(Error::LockNotAvailable { table: tid }));

    // Drop t2: t1 MUST still hold its pre-existing Shared lock on r0!
    drop(t2);
    let t3 = e.begin();
    assert_eq!(
        t3.lock_row(tid, r0, LockMode::Update, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid }),
        "t1 lost its pre-existing Shared lock after upgrade timeout"
    );
    assert_eq!(
        t3.lock_row(tid, r0, LockMode::Share, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );
    drop(t3);
    drop(t1);
}

#[test]
fn escalated_table_lock_still_checks_row_changed_after() {
    let vfs = Arc::new(SimVfs::new(9112));
    let cfg = EngineConfig {
        max_row_locks_per_transaction: 2,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 5);

    let t1 = e.begin();

    // T2 updates ids[4] after T1's snapshot and commits.
    let mut t2 = e.begin();
    t2.update(
        tid,
        ids[4],
        Row::new(vec![Value::Int64(4), Value::Int64(999)]),
    )
    .unwrap();
    t2.commit().unwrap();

    // T1 locks ids[0..3] (escalating to table Exclusive).
    for &id in &ids[0..3] {
        assert_eq!(
            t1.lock_row(tid, id, LockMode::Update, LockWait::Wait),
            Ok(LockOutcome::Acquired)
        );
    }

    // Even though T1 holds an escalated table Exclusive lock covering ids[4], locking ids[4]
    // MUST still run `row_changed_after`: SkipLocked skips it, Wait returns WriteConflict.
    assert_eq!(
        t1.lock_row(tid, ids[4], LockMode::Update, LockWait::SkipLocked),
        Ok(LockOutcome::Skipped)
    );
    assert!(matches!(
        t1.lock_row(tid, ids[4], LockMode::Update, LockWait::Wait),
        Err(Error::WriteConflict { .. })
    ));
}

#[test]
fn savepoint_rollback_restores_staged_sequence_overrides_without_clobbering_other_sequences() {
    use rizzdb_core::SequenceDef;

    let vfs = Arc::new(SimVfs::new(9111));
    let e = Engine::create(vfs, EngineConfig::default()).unwrap();
    let mut tx = e.begin();
    let seq = SequenceDef {
        id: rizzdb_core::SequenceId::ZERO,
        name: rizzdb_core::ObjectName::in_public("my_seq"),
        data_type: DataType::Int64,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        start_value: 1,
        cache: 1,
        cycle: false,
        last_value: 1,
        is_called: false,
        owned_by: None,
        owned_by_id: None,
        identity: None,
    };
    let seq_other = SequenceDef {
        name: rizzdb_core::ObjectName::in_public("other_seq"),
        ..seq.clone()
    };
    tx.create_sequence(seq.clone(), false).unwrap();
    tx.create_sequence(seq_other, false).unwrap();
    assert_eq!(
        tx.sequence_accessor()
            .advance(&rizzdb_core::ObjectName::in_public("my_seq"))
            .unwrap(),
        1
    );
    assert_eq!(
        tx.sequence_accessor()
            .advance(&rizzdb_core::ObjectName::in_public("my_seq"))
            .unwrap(),
        2
    );

    // Inside a savepoint, ALTER SEQUENCE RESTART removes `my_seq`'s override, while `other_seq`
    // advances non-transactionally. Rolling back the savepoint must restore `my_seq` to 2 AND
    // preserve `other_seq`'s advance (must return 2, not repeat 1).
    let sp = tx.savepoint();
    let mut restarted = seq;
    restarted.last_value = 100;
    restarted.is_called = false;
    tx.alter_sequence_with_restart(restarted, true).unwrap();
    assert_eq!(
        tx.sequence_accessor()
            .advance(&rizzdb_core::ObjectName::in_public("other_seq"))
            .unwrap(),
        1
    );
    tx.rollback_to(sp);

    assert_eq!(
        tx.sequence_accessor()
            .advance(&rizzdb_core::ObjectName::in_public("my_seq"))
            .unwrap(),
        3,
        "rolling back ALTER SEQUENCE inside savepoint must restore staged_seq_overrides"
    );
    assert_eq!(
        tx.sequence_accessor()
            .advance(&rizzdb_core::ObjectName::in_public("other_seq"))
            .unwrap(),
        2,
        "rolling back ALTER SEQUENCE on my_seq must not clobber unrelated other_seq nextval"
    );
    tx.commit().unwrap();
}

#[test]
fn four_mode_row_lock_matrix_escalation_and_skip_locked_upgrade_rollback() {
    let vfs = Arc::new(SimVfs::new(9120));
    let cfg = EngineConfig {
        max_row_locks_per_transaction: 2,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 5);

    // 1. KeyShare + NoKeyUpdate coexist on the same row; KeyShare + Update and Share + NoKeyUpdate conflict.
    {
        let ks = e.begin();
        assert_eq!(
            ks.lock_row(tid, ids[0], LockMode::KeyShare, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );
        let nku = e.begin();
        assert_eq!(
            nku.lock_row(tid, ids[0], LockMode::NoKeyUpdate, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );
        let upd = e.begin();
        assert_eq!(
            upd.lock_row(tid, ids[0], LockMode::Update, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid })
        );
        // Share conflicts with NoKeyUpdate.
        assert_eq!(
            upd.lock_row(tid, ids[0], LockMode::Share, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid })
        );
        // Second NoKeyUpdate conflicts with first NoKeyUpdate.
        assert_eq!(
            upd.lock_row(tid, ids[0], LockMode::NoKeyUpdate, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid })
        );
        drop((upd, nku, ks));
    }

    // 2. Escalating KeyShare row locks escalates to TableLockMode::KeyShare, which remains
    //    compatible with concurrent NoKeyUpdate (and non-key DML updates) while blocking Update.
    {
        let ks = e.begin();
        for &id in &ids[0..3] {
            assert_eq!(
                ks.lock_row(tid, id, LockMode::KeyShare, LockWait::Wait),
                Ok(LockOutcome::Acquired)
            );
        }
        let mut nku = e.begin();
        assert_eq!(
            nku.lock_row(tid, ids[4], LockMode::NoKeyUpdate, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );
        nku.update_columns(tid, ids[4], &[(ColumnId::new(1), Value::Int64(42))])
            .unwrap();
        nku.commit().unwrap();

        let upd = e.begin();
        assert_eq!(
            upd.lock_row(tid, ids[4], LockMode::Update, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid }),
            "escalated TableLockMode::KeyShare must block row Update"
        );
        drop((upd, ks));
    }

    // 3. Failed/skipped post-acquire upgrade (KeyShare -> Update) reverts cleanly to KeyShare
    //    without leaking Update and without dropping the pre-existing KeyShare lock.
    {
        let tx1 = e.begin();
        assert_eq!(
            tx1.lock_row(tid, ids[0], LockMode::KeyShare, LockWait::NoWait),
            Ok(LockOutcome::Acquired)
        );

        // TX2 performs a non-key update on ids[0] (acquiring NoKeyUpdate, compatible with TX1's
        // KeyShare) and commits after TX1's snapshot.
        let mut tx2 = e.begin();
        tx2.update_columns(tid, ids[0], &[(ColumnId::new(1), Value::Int64(777))])
            .unwrap();
        tx2.commit().unwrap();

        // TX1 tries to upgrade ids[0] to Update with SKIP LOCKED: acquires Update, sees
        // row_changed_after(ids[0]) == true, returns Skipped, and MUST revert to KeyShare.
        assert_eq!(
            tx1.lock_row(tid, ids[0], LockMode::Update, LockWait::SkipLocked),
            Ok(LockOutcome::Skipped)
        );
        // Re-locking ids[0] as KeyShare MUST still run row_changed_after (returning Skipped /
        // WriteConflict) because KeyShare allowed TX2's non-key commit, while preserving TX1's
        // existing KeyShare lock.
        assert_eq!(
            tx1.lock_row(tid, ids[0], LockMode::KeyShare, LockWait::SkipLocked),
            Ok(LockOutcome::Skipped)
        );
        assert!(matches!(
            tx1.lock_row(tid, ids[0], LockMode::KeyShare, LockWait::Wait),
            Err(Error::WriteConflict { .. })
        ));

        // TX3 can take NoKeyUpdate (proving Update was NOT leaked), while TX3 Update still fails
        // (proving TX1's pre-existing KeyShare was NOT dropped).
        let tx3 = e.begin();
        assert_eq!(
            tx3.lock_row(tid, ids[0], LockMode::NoKeyUpdate, LockWait::NoWait),
            Ok(LockOutcome::Acquired),
            "SKIP LOCKED upgrade rollback must downgrade Update back to KeyShare"
        );
        assert_eq!(
            tx3.lock_row(tid, ids[0], LockMode::Update, LockWait::NoWait),
            Err(Error::LockNotAvailable { table: tid }),
            "SKIP LOCKED upgrade rollback must preserve TX1's pre-existing KeyShare lock"
        );
        drop((tx3, tx1));
    }
}

#[test]
fn staged_alter_sequence_preserves_non_transactional_advances() {
    let e = Engine::create(Arc::new(SimVfs::new(42)), EngineConfig::default()).unwrap();
    let seq_name = rizzdb_core::ObjectName::in_public("s_mono");
    {
        let mut tx = e.begin();
        let def =
            rizzdb_core::SequenceDef::new_default(seq_name.clone(), DataType::Int64, None, None)
                .unwrap();
        tx.create_sequence(def, false).unwrap();
        tx.commit().unwrap();
    }

    // 1. 1-session: `BEGIN; nextval(s); ALTER SEQUENCE s INCREMENT BY 2; nextval(s); COMMIT;`
    {
        let mut tx = e.begin();
        assert_eq!(tx.advance_sequence(&seq_name).unwrap(), 1);
        let mut alt = (*tx.sequence_def(&seq_name).unwrap()).clone();
        alt.increment = 2;
        tx.alter_sequence(alt).unwrap();
        // Post-ALTER advance inside the same transaction must continue from 1 -> 3, not 1.
        assert_eq!(tx.advance_sequence(&seq_name).unwrap(), 3);
        tx.commit().unwrap();
    }
    {
        let tx = e.begin();
        assert_eq!(
            tx.advance_sequence(&seq_name).unwrap(),
            5,
            "committed AlterSequence must preserve pre-ALTER and post-ALTER advances"
        );
    }

    // 2. 2-session rebase: Session A stages metadata-only AlterSequence (e.g. RENAME/INCREMENT)
    // while Session B advances the sequence non-transactionally before Session A commits.
    {
        let mut tx_a = e.begin();
        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.increment = 1;
        tx_a.alter_sequence(alt).unwrap();

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 7);
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 9);
        tx_b.commit().unwrap();

        tx_a.commit().unwrap();
    }
    {
        let tx = e.begin();
        assert_eq!(
            tx.advance_sequence(&seq_name).unwrap(),
            10,
            "2-session metadata AlterSequence must rebase onto concurrent nextval advances"
        );
    }

    // 3. 2-session concurrent advance conflict: Session A advances post-ALTER locally AND
    // Session B advances concurrently -> commit must fail with WriteConflict (40001).
    {
        let mut tx_a = e.begin();
        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.cache = 4;
        tx_a.alter_sequence(alt).unwrap();
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 11);

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 11);
        tx_b.commit().unwrap();

        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "conflicting post-ALTER local advance + concurrent advance must return WriteConflict"
        );
    }

    // 4. Savepoint rollback of explicit RESTART restores non-restarted rebase semantics.
    {
        let mut tx_a = e.begin();
        let sp = tx_a.savepoint();
        let mut restarted = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        restarted.last_value = 1;
        restarted.is_called = false;
        tx_a.alter_sequence_with_restart(restarted, true).unwrap();
        tx_a.rollback_to(sp);

        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.cache = 2;
        tx_a.alter_sequence(alt).unwrap();

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 12);
        tx_b.commit().unwrap();

        tx_a.commit().unwrap();
    }
    {
        let tx = e.begin();
        assert_eq!(
            tx.advance_sequence(&seq_name).unwrap(),
            13,
            "rolling back RESTART savepoint must re-enable commit-time rebase"
        );
    }

    // 5. Multiple non-restarting ALTER SEQUENCE ops after a local nextval must keep tracking
    // local advances so a concurrent nextval still fails with WriteConflict (no duplicate/rewind).
    {
        let mut tx_a = e.begin();
        let mut alt1 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt1.increment = 5;
        tx_a.alter_sequence(alt1).unwrap();
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 18);
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 23);

        // Second & third metadata-only ALTERs absorb and preserve the local advance.
        let mut alt2 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt2.max_value = 10_000;
        tx_a.alter_sequence(alt2).unwrap();
        let mut alt3 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt3.cache = 8;
        tx_a.alter_sequence(alt3).unwrap();
        assert_eq!(tx_a.sequence_def(&seq_name).unwrap().last_value, 23);

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 14);
        tx_b.commit().unwrap();

        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "multi-ALTER sequence with absorbed local advance must conflict with concurrent nextval"
        );
    }
    // Verify tx_b's committed value (14) was preserved monotonically.
    {
        let tx = e.begin();
        assert_eq!(tx.advance_sequence(&seq_name).unwrap(), 15);
    }

    // 6. Without concurrent advances, multiple non-restarting ALTERs after a local advance
    // preserve the local value monotonically across commit.
    {
        let mut tx_a = e.begin();
        let mut alt1 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt1.increment = 5;
        tx_a.alter_sequence(alt1).unwrap();
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 20);
        let mut alt2 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt2.max_value = 20_000;
        tx_a.alter_sequence(alt2).unwrap();
        let mut alt3 = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt3.cache = 1;
        tx_a.alter_sequence(alt3).unwrap();
        tx_a.commit().unwrap();
    }
    {
        let tx = e.begin();
        assert_eq!(
            tx.advance_sequence(&seq_name).unwrap(),
            25,
            "absorbed local advance must survive subsequent metadata-only ALTERs"
        );
    }

    // 7. Local nextval after ALTER followed by explicit RESTART must STILL conflict with a
    // concurrent nextval so both transactions never commit having observed duplicate outputs.
    {
        let mut tx_a = e.begin();
        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.cache = 2;
        tx_a.alter_sequence(alt).unwrap();
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 30);

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 30);
        tx_b.commit().unwrap();

        let mut restarted = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        restarted.last_value = 100;
        restarted.is_called = false;
        tx_a.alter_sequence_with_restart(restarted, true).unwrap();

        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "local nextval followed by RESTART must conflict with concurrent nextval"
        );
    }

    // 8. Local nextval after ALTER followed by DROP SEQUENCE must STILL conflict with a
    // concurrent nextval.
    {
        let mut tx_a = e.begin();
        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.cache = 3;
        tx_a.alter_sequence(alt).unwrap();
        assert_eq!(tx_a.advance_sequence(&seq_name).unwrap(), 35);

        let tx_b = e.begin();
        assert_eq!(tx_b.advance_sequence(&seq_name).unwrap(), 35);
        tx_b.commit().unwrap();

        tx_a.drop_sequence(&seq_name, false).unwrap();
        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "local nextval followed by DROP SEQUENCE must conflict with concurrent nextval"
        );
    }

    // 9. Commit-time rebase onto concurrent setval outside the altered MAXVALUE must fail
    // validation and abort with WriteConflict instead of committing an invalid SequenceDef.
    {
        let mut tx_a = e.begin();
        let mut alt = (*tx_a.sequence_def(&seq_name).unwrap()).clone();
        alt.max_value = 40;
        tx_a.alter_sequence(alt).unwrap();

        let tx_b = e.begin();
        assert_eq!(tx_b.set_sequence_value(&seq_name, 50, false).unwrap(), 50);
        tx_b.commit().unwrap();

        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "rebasing onto out-of-bounds concurrent setval must abort with WriteConflict"
        );
    }

    // 10. Direct SequenceDef::validate rejects out-of-bounds last_value (RESTART > MAXVALUE).
    {
        let mut tx = e.begin();
        let mut bad = (*tx.sequence_def(&seq_name).unwrap()).clone();
        bad.max_value = 100;
        bad.last_value = 500;
        bad.is_called = false;
        assert!(
            tx.alter_sequence_with_restart(bad, true).is_err(),
            "SequenceDef::validate must reject last_value > max_value"
        );
    }
}
