//! Exhaustive Loom models of [`RowLockTable`] (`ADR-0082`), driving the real sharded
//! multi-granularity lock table through `rizzdb_sync::sync` primitives:
//!
//! 1. `loom_intent_table_escalation_mutual_exclusion`: row `Exclusive` (`IX` + row lock) vs
//!    table `Exclusive` (`X`) escalation — proves zero mutual-exclusion overlap and clean drain.
//! 2. `loom_table_shared_vs_row_exclusive_mutual_exclusion`: table `Shared` (`S`) escalation vs
//!    row `Exclusive` (`IX` + row lock) — proves zero mutual-exclusion overlap.
//! 3. `loom_upgrade_cancel_preserves_shared_lock`: `Shared -> Exclusive` upgrade racing against
//!    timeout/close and concurrent holder release — proves the pre-existing `Shared` lock is
//!    never lost when the upgrade fails, and `release_all` leaves the table empty.
//! 4. `loom_concurrent_deadlock_detection_breaks_cycle`: 2-way deadlock (`T1: R1->R2`,
//!    `T2: R2->R1`) — proves on-demand live DFS always breaks the cycle with exactly one
//!    `DeadlockDetected` victim while the other succeeds.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use rizzdb_core::ctx::SharedResources;
use rizzdb_core::{Error, LockMode, LockWait, RowId, TxnId};
use rizzdb_sync::clock::{Clock, MonoTime};
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, check_model, lock};

use super::{AcquireResult, RowLockTable, TableLockMode};
use crate::catalog::CommittedTableId;

const T: CommittedTableId = CommittedTableId::ZERO;
const R1: RowId = RowId::new(1);
const R2: RowId = RowId::new(2);
const TX1: TxnId = TxnId::new(1);
const TX2: TxnId = TxnId::new(2);
const TX3: TxnId = TxnId::new(3);

/// Minimal Loom-tracked clock for deterministic timeout wakeups inside Loom models.
#[derive(Debug)]
struct LoomClock {
    now: AtomicU64,
    wakes: Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
}

impl LoomClock {
    fn new() -> Self {
        Self {
            now: AtomicU64::new(0),
            wakes: Mutex::new(Vec::new()),
        }
    }

    fn advance_ns(&self, ns: u64) {
        self.now.fetch_add(ns, Ordering::AcqRel);
        let live: Vec<_> = {
            let mut wakes = lock(&self.wakes);
            wakes.retain(|w| w.strong_count() > 0);
            wakes.iter().filter_map(std::sync::Weak::upgrade).collect()
        };
        for wake in live {
            wake();
        }
    }
}

impl Clock for LoomClock {
    fn now(&self) -> MonoTime {
        MonoTime(self.now.load(Ordering::Acquire))
    }

    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        lock(&self.wakes).push(wake);
    }
}

#[test]
fn loom_intent_table_escalation_mutual_exclusion() {
    check_model("intent_table_escalation_mutual_exclusion", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 1));
        let clock = Arc::new(LoomClock::new());
        let row_active = Arc::new(AtomicBool::new(false));
        let table_active = Arc::new(AtomicBool::new(false));

        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let ra1 = Arc::clone(&row_active);
        let ta1 = Arc::clone(&table_active);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt1
                .acquire_row(
                    TX1,
                    T,
                    R1,
                    LockMode::Update,
                    None,
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c1,
                )
                .unwrap();
            assert!(matches!(
                res,
                AcquireResult::Immediate | AcquireResult::AfterWait
            ));
            ra1.store(true, Ordering::SeqCst);
            assert!(
                !ta1.load(Ordering::SeqCst),
                "row Exclusive overlapped with table Exclusive"
            );
            ra1.store(false, Ordering::SeqCst);
            lt1.release_all(TX1, &[(T, R1)], &[T]);
        });

        let lt2 = Arc::clone(&lt);
        let c2 = Arc::clone(&clock);
        let ra2 = Arc::clone(&row_active);
        let ta2 = Arc::clone(&table_active);
        let h2 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt2
                .acquire_table_mode(
                    TX2,
                    T,
                    TableLockMode::Update,
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c2,
                )
                .unwrap();
            assert!(matches!(
                res,
                AcquireResult::Immediate | AcquireResult::AfterWait
            ));
            ta2.store(true, Ordering::SeqCst);
            assert!(
                !ra2.load(Ordering::SeqCst),
                "table Exclusive overlapped with row Exclusive"
            );
            ta2.store(false, Ordering::SeqCst);
            lt2.release_all(TX2, &[], &[T]);
        });

        h1.join().unwrap();
        h2.join().unwrap();
        assert!(lt.is_empty(), "lock table must drain completely");
    });
}

#[test]
fn loom_table_shared_vs_row_exclusive_mutual_exclusion() {
    check_model("table_shared_vs_row_exclusive_mutual_exclusion", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 1));
        let clock = Arc::new(LoomClock::new());
        let row_active = Arc::new(AtomicBool::new(false));
        let table_active = Arc::new(AtomicBool::new(false));

        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let ra1 = Arc::clone(&row_active);
        let ta1 = Arc::clone(&table_active);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            lt1.acquire_table_mode(
                TX1,
                T,
                TableLockMode::Share,
                LockWait::Wait,
                None,
                &stmt,
                &*c1,
            )
            .unwrap();
            ta1.store(true, Ordering::SeqCst);
            assert!(
                !ra1.load(Ordering::SeqCst),
                "table Shared overlapped with row Exclusive"
            );
            ta1.store(false, Ordering::SeqCst);
            lt1.release_all(TX1, &[], &[T]);
        });

        let lt2 = Arc::clone(&lt);
        let c2 = Arc::clone(&clock);
        let ra2 = Arc::clone(&row_active);
        let ta2 = Arc::clone(&table_active);
        let h2 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            lt2.acquire_row(
                TX2,
                T,
                R1,
                LockMode::Update,
                None,
                LockWait::Wait,
                None,
                &stmt,
                &*c2,
            )
            .unwrap();
            ra2.store(true, Ordering::SeqCst);
            assert!(
                !ta2.load(Ordering::SeqCst),
                "row Exclusive overlapped with table Shared"
            );
            ra2.store(false, Ordering::SeqCst);
            lt2.release_all(TX2, &[(T, R1)], &[T]);
        });

        h1.join().unwrap();
        h2.join().unwrap();
        assert!(lt.is_empty(), "lock table must drain completely");
    });
}

#[test]
fn loom_upgrade_cancel_preserves_shared_lock() {
    check_model("upgrade_cancel_preserves_shared_lock", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 1));
        let clock = Arc::new(LoomClock::new());
        let stmt0 = SharedResources::default();

        // Both TX1 and TX2 hold Shared on (T, R1) (with IS on T).
        lt.acquire_row(
            TX1,
            T,
            R1,
            LockMode::Share,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();
        lt.acquire_row(
            TX2,
            T,
            R1,
            LockMode::Share,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();

        // Thread 1 tries to upgrade (T, R1) Shared -> Exclusive with a 10 ns timeout.
        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            lt1.acquire_row(
                TX1,
                T,
                R1,
                LockMode::Update,
                Some(TableLockMode::IntentShare),
                LockWait::Wait,
                Some(Duration::from_nanos(10)),
                &stmt,
                &*c1,
            )
        });

        // Thread 2 races releasing TX2's Shared lock against advancing the clock past timeout.
        let lt2 = Arc::clone(&lt);
        let c2 = Arc::clone(&clock);
        let h2 = loom::thread::spawn(move || {
            c2.advance_ns(20);
            lt2.release_all(TX2, &[(T, R1)], &[T]);
        });

        let upg = h1.join().unwrap();
        h2.join().unwrap();

        // Regardless of whether the upgrade won the race or timed out, TX1 must STILL hold at
        // least Share on (T, R1), so TX3 Update NoWait MUST fail.
        let tx3_x = lt.acquire_row(
            TX3,
            T,
            R1,
            LockMode::Update,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        );
        assert_eq!(
            tx3_x,
            Err(Error::LockNotAvailable { table: T.raw() }),
            "TX1 lost its pre-existing Share lock after upgrade outcome {upg:?}"
        );

        match upg {
            Ok(AcquireResult::Immediate | AcquireResult::AfterWait) => {
                // Upgrade succeeded: TX3 Share NoWait must also fail.
                let tx3_s = lt.acquire_row(
                    TX3,
                    T,
                    R1,
                    LockMode::Share,
                    None,
                    LockWait::NoWait,
                    None,
                    &stmt0,
                    &*clock,
                );
                assert_eq!(tx3_s, Err(Error::LockNotAvailable { table: T.raw() }));
            }
            Err(Error::LockNotAvailable { table }) => {
                assert_eq!(table, T.raw());
                // Upgrade timed out: TX1 kept Share, so TX3 Share NoWait MUST succeed.
                let tx3_s = lt
                    .acquire_row(
                        TX3,
                        T,
                        R1,
                        LockMode::Share,
                        None,
                        LockWait::NoWait,
                        None,
                        &stmt0,
                        &*clock,
                    )
                    .unwrap();
                assert_eq!(tx3_s, AcquireResult::Immediate);
                lt.release_all(TX3, &[(T, R1)], &[T]);
                // Also verify `T` was restored from `IntentUpdate` back to `IntentShare` (not
                // leaked as `IntentUpdate`), so `TX3` can acquire table `Share`.
                let tx3_table_s = lt
                    .acquire_table_mode(
                        TX3,
                        T,
                        TableLockMode::Share,
                        LockWait::NoWait,
                        None,
                        &stmt0,
                        &*clock,
                    )
                    .unwrap();
                assert_eq!(tx3_table_s, AcquireResult::Immediate);
                lt.release_all(TX3, &[], &[T]);
            }
            other => panic!("unexpected upgrade outcome: {other:?}"),
        }

        lt.release_all(TX1, &[(T, R1)], &[T]);
        assert!(lt.is_empty(), "lock table must drain completely");
    });
}

#[test]
fn loom_close_wakes_blocked_waiter_cleanly() {
    check_model("close_wakes_blocked_waiter_cleanly", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 1));
        let clock = Arc::new(LoomClock::new());
        let stmt0 = SharedResources::default();

        lt.acquire_row(
            TX1,
            T,
            R1,
            LockMode::Update,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();

        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt1.acquire_row(
                TX2,
                T,
                R1,
                LockMode::Update,
                None,
                LockWait::Wait,
                None,
                &stmt,
                &*c1,
            );
            if res.is_ok() {
                lt1.release_all(TX2, &[(T, R1)], &[T]);
            }
            res
        });

        let lt2 = Arc::clone(&lt);
        let h2 = loom::thread::spawn(move || {
            lt2.close();
            lt2.release_all(TX1, &[(T, R1)], &[T]);
        });

        let res = h1.join().unwrap();
        h2.join().unwrap();
        assert!(
            matches!(
                res,
                Err(Error::Closed) | Ok(AcquireResult::Immediate | AcquireResult::AfterWait)
            ),
            "blocked waiter must either see Error::Closed or be granted before close: {res:?}"
        );
        assert!(
            lt.is_empty(),
            "lock table must drain completely after close"
        );
    });
}

#[test]
fn loom_concurrent_deadlock_detection_breaks_cycle() {
    check_model("concurrent_deadlock_detection_breaks_cycle", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 2));
        let clock = Arc::new(LoomClock::new());
        let stmt0 = SharedResources::default();

        // TX1 holds R1, TX2 holds R2 (both Update with IntentUpdate on T).
        lt.acquire_row(
            TX1,
            T,
            R1,
            LockMode::Update,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();
        lt.acquire_row(
            TX2,
            T,
            R2,
            LockMode::Update,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();

        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt1.acquire_row(
                TX1,
                T,
                R2,
                LockMode::Update,
                Some(TableLockMode::IntentUpdate),
                LockWait::Wait,
                None,
                &stmt,
                &*c1,
            );
            match res {
                Ok(_) => {
                    lt1.release_all(TX1, &[(T, R1), (T, R2)], &[T]);
                    Ok(())
                }
                Err(e) => {
                    lt1.release_all(TX1, &[(T, R1)], &[T]);
                    Err(e)
                }
            }
        });

        let lt2 = Arc::clone(&lt);
        let c2 = Arc::clone(&clock);
        let h2 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt2.acquire_row(
                TX2,
                T,
                R1,
                LockMode::Update,
                Some(TableLockMode::IntentUpdate),
                LockWait::Wait,
                None,
                &stmt,
                &*c2,
            );
            match res {
                Ok(_) => {
                    lt2.release_all(TX2, &[(T, R2), (T, R1)], &[T]);
                    Ok(())
                }
                Err(e) => {
                    lt2.release_all(TX2, &[(T, R2)], &[T]);
                    Err(e)
                }
            }
        });

        let r1 = h1.join().unwrap();
        let r2 = h2.join().unwrap();
        let deadlocks = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(Error::DeadlockDetected)))
            .count();
        let successes = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        assert_eq!(
            (deadlocks, successes),
            (1, 1),
            "exactly one victim must get DeadlockDetected and the other must succeed: {r1:?} / {r2:?}"
        );
        assert!(lt.is_empty(), "lock table must drain completely");
    });
}

#[test]
fn loom_key_share_and_no_key_update_coexist_then_upgrade_deadlock() {
    check_model(
        "key_share_and_no_key_update_coexist_then_upgrade_deadlock",
        4,
        || {
            let lt = Arc::new(RowLockTable::with_shards(1, 1));
            let clock = Arc::new(LoomClock::new());
            let stmt0 = SharedResources::default();

            // KeyShare and NoKeyUpdate must coexist on the same row without blocking.
            assert_eq!(
                lt.acquire_row(
                    TX1,
                    T,
                    R1,
                    LockMode::KeyShare,
                    None,
                    LockWait::NoWait,
                    None,
                    &stmt0,
                    &*clock,
                )
                .unwrap(),
                AcquireResult::Immediate
            );
            assert_eq!(
                lt.acquire_row(
                    TX2,
                    T,
                    R1,
                    LockMode::NoKeyUpdate,
                    None,
                    LockWait::NoWait,
                    None,
                    &stmt0,
                    &*clock,
                )
                .unwrap(),
                AcquireResult::Immediate
            );

            // Both upgrade to Update on the same row -> symmetric upgrade deadlock.
            let lt1 = Arc::clone(&lt);
            let c1 = Arc::clone(&clock);
            let h1 = loom::thread::spawn(move || {
                let stmt = SharedResources::default();
                let res = lt1.acquire_row(
                    TX1,
                    T,
                    R1,
                    LockMode::Update,
                    Some(TableLockMode::IntentKeyShare),
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c1,
                );
                lt1.release_all(TX1, &[(T, R1)], &[T]);
                res
            });

            let lt2 = Arc::clone(&lt);
            let c2 = Arc::clone(&clock);
            let h2 = loom::thread::spawn(move || {
                let stmt = SharedResources::default();
                let res = lt2.acquire_row(
                    TX2,
                    T,
                    R1,
                    LockMode::Update,
                    Some(TableLockMode::IntentNoKeyUpdate),
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c2,
                );
                lt2.release_all(TX2, &[(T, R1)], &[T]);
                res
            });

            let r1 = h1.join().unwrap();
            let r2 = h2.join().unwrap();
            let deadlocks = [&r1, &r2]
                .iter()
                .filter(|r| matches!(r, Err(Error::DeadlockDetected)))
                .count();
            let successes = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
            assert_eq!(
                (deadlocks, successes),
                (1, 1),
                "exactly one upgrade must get DeadlockDetected and the other must succeed: {r1:?} / {r2:?}"
            );
            assert!(lt.is_empty(), "lock table must drain completely");
        },
    );
}

#[test]
fn loom_immediate_upgrade_refreshes_wait_graph() {
    check_model("immediate_upgrade_refreshes_wait_graph", 4, || {
        let lt = Arc::new(RowLockTable::with_shards(1, 2));
        let clock = Arc::new(LoomClock::new());
        let stmt0 = SharedResources::default();

        // TX1 holds KeyShare on R1 and Update on R2; TX2 holds KeyShare on R1; TX3 holds Share on R1.
        lt.acquire_row(
            TX1,
            T,
            R1,
            LockMode::KeyShare,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();
        lt.acquire_row(
            TX1,
            T,
            R2,
            LockMode::Update,
            Some(TableLockMode::IntentKeyShare),
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();
        lt.acquire_row(
            TX2,
            T,
            R1,
            LockMode::KeyShare,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();
        lt.acquire_row(
            TX3,
            T,
            R1,
            LockMode::Share,
            None,
            LockWait::NoWait,
            None,
            &stmt0,
            &*clock,
        )
        .unwrap();

        // Thread 1: TX1 queues upgrade KeyShare -> NoKeyUpdate on R1 (initially blocked only by TX3).
        let lt1 = Arc::clone(&lt);
        let c1 = Arc::clone(&clock);
        let h1 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            let res = lt1.acquire_row(
                TX1,
                T,
                R1,
                LockMode::NoKeyUpdate,
                Some(TableLockMode::IntentUpdate),
                LockWait::Wait,
                None,
                &stmt,
                &*c1,
            );
            lt1.release_all(TX1, &[(T, R1), (T, R2)], &[T]);
            res
        });

        // Thread 2: TX2 upgrades R1 KeyShare -> Share immediately in place (becoming a new
        // blocker of TX1's queued NoKeyUpdate), then requests R2 Update (blocked by TX1).
        // Without WaitGraph refresh on immediate upgrade, TX2 -> TX1 -> TX2 would hang forever.
        let lt2 = Arc::clone(&lt);
        let c2 = Arc::clone(&clock);
        let h2 = loom::thread::spawn(move || {
            let stmt = SharedResources::default();
            assert_eq!(
                lt2.acquire_row(
                    TX2,
                    T,
                    R1,
                    LockMode::Share,
                    Some(TableLockMode::IntentKeyShare),
                    LockWait::NoWait,
                    None,
                    &stmt,
                    &*c2,
                )
                .unwrap(),
                AcquireResult::Immediate
            );
            let res = lt2.acquire_row(
                TX2,
                T,
                R2,
                LockMode::Update,
                Some(TableLockMode::IntentShare),
                LockWait::Wait,
                None,
                &stmt,
                &*c2,
            );
            if res.is_ok() {
                lt2.release_all(TX2, &[(T, R1), (T, R2)], &[T]);
            } else {
                lt2.release_all(TX2, &[(T, R1)], &[T]);
            }
            lt2.release_all(TX3, &[(T, R1)], &[T]);
            res
        });

        let r1 = h1.join().unwrap();
        let r2 = h2.join().unwrap();
        let deadlocks = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(Error::DeadlockDetected)))
            .count();
        let successes = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        assert_eq!(
            (deadlocks, successes),
            (1, 1),
            "cycle via immediate in-place upgrade must be broken cleanly: {r1:?} / {r2:?}"
        );
        assert!(lt.is_empty(), "lock table must drain completely");
    });
}

#[test]
fn loom_table_key_share_allows_row_no_key_update_and_blocks_row_update() {
    check_model(
        "table_key_share_allows_row_no_key_update_and_blocks_row_update",
        4,
        || {
            let lt = Arc::new(RowLockTable::with_shards(1, 1));
            let clock = Arc::new(LoomClock::new());
            let ks_table_active = Arc::new(AtomicBool::new(false));
            let row_update_active = Arc::new(AtomicBool::new(false));

            let lt1 = Arc::clone(&lt);
            let c1 = Arc::clone(&clock);
            let ks1 = Arc::clone(&ks_table_active);
            let ru1 = Arc::clone(&row_update_active);
            let h1 = loom::thread::spawn(move || {
                let stmt = SharedResources::default();
                lt1.acquire_table_mode(
                    TX1,
                    T,
                    TableLockMode::KeyShare,
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c1,
                )
                .unwrap();
                ks1.store(true, Ordering::SeqCst);
                assert!(
                    !ru1.load(Ordering::SeqCst),
                    "table KeyShare overlapped with row Update"
                );
                ks1.store(false, Ordering::SeqCst);
                lt1.release_all(TX1, &[], &[T]);
            });

            let lt2 = Arc::clone(&lt);
            let c2 = Arc::clone(&clock);
            let ks2 = Arc::clone(&ks_table_active);
            let ru2 = Arc::clone(&row_update_active);
            let h2 = loom::thread::spawn(move || {
                let stmt = SharedResources::default();
                // Row NoKeyUpdate MUST succeed immediately even while TX1 holds table KeyShare.
                assert_eq!(
                    lt2.acquire_row(
                        TX2,
                        T,
                        R1,
                        LockMode::NoKeyUpdate,
                        None,
                        LockWait::NoWait,
                        None,
                        &stmt,
                        &*c2,
                    )
                    .unwrap(),
                    AcquireResult::Immediate
                );
                // Upgrading to row Update MUST wait for TX1's table KeyShare to release.
                lt2.acquire_row(
                    TX2,
                    T,
                    R1,
                    LockMode::Update,
                    Some(TableLockMode::IntentNoKeyUpdate),
                    LockWait::Wait,
                    None,
                    &stmt,
                    &*c2,
                )
                .unwrap();
                ru2.store(true, Ordering::SeqCst);
                assert!(
                    !ks2.load(Ordering::SeqCst),
                    "row Update overlapped with table KeyShare"
                );
                ru2.store(false, Ordering::SeqCst);
                lt2.release_all(TX2, &[(T, R1)], &[T]);
            });

            h1.join().unwrap();
            h2.join().unwrap();
            assert!(lt.is_empty(), "lock table must drain completely");
        },
    );
}

#[test]
fn loom_clock_meets_clock_contract() {
    check_model("loom_clock_meets_clock_contract", 1, || {
        let clock = LoomClock::new();
        let t0 = clock.now();
        assert_eq!(
            clock.before_wait(std::time::Duration::from_millis(3)),
            std::time::Duration::from_millis(3)
        );
        let wakes = Arc::new(rizzdb_sync::sync::AtomicU64::new(0));
        let wakes_c = Arc::clone(&wakes);
        let hook: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            wakes_c.fetch_add(1, Ordering::SeqCst);
        });
        clock.on_advance(std::sync::Arc::downgrade(&hook));
        clock.advance_ns(1_000_000);
        assert!(clock.now() > t0);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        drop(hook);
        clock.advance_ns(1_000_000);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    });
}
