//! Transaction kinds, the two horizons, the read-write age limit and the read-only
//! guarantee.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, Horizons, PinPolicy, RetentionBudget, SimClock, TestHooks};

fn kv() -> TableDefInput {
    TableDefInput {
        name: "kv".to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

/// Tests asserting the reference authority's physical reclamation (versions removed, one
/// version per row) pin it.
fn reference(config: EngineConfig) -> EngineConfig {
    EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        ..config
    }
}

/// An LSM table (the default storage, named explicitly).
fn lsm(config: EngineConfig) -> EngineConfig {
    EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Lsm,
        ..config
    }
}

fn engine_with(config: EngineConfig) -> (Engine, TableId) {
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    let (t, _) = e.create_table(kv()).unwrap();
    (e, t)
}

/// An engine on a simulated clock, with `n` rows `k = 0..n, v = 0`.
fn sim_engine(n: i64, config: EngineConfig) -> (Engine, TableId, Arc<SimClock>, Vec<RowId>) {
    let clock = SimClock::new();
    let (e, t) = engine_with(EngineConfig {
        clock: clock.clone(),
        ..config
    });
    let mut tx = e.begin();
    let ids = (0..n).map(|k| tx.insert(t, row(k, 0)).unwrap()).collect();
    tx.commit().unwrap();
    (e, t, clock, ids)
}

fn update(e: &Engine, t: TableId, id: RowId, k: i64, v: i64) {
    let mut tx = e.begin();
    tx.update(t, id, row(k, v)).unwrap();
    tx.commit().unwrap();
}

/// Exit criterion 2: a long read-only snapshot holds the version horizon only. While
/// read-write transactions churn and GC runs, the recent-change table stays bounded by the
/// writes after the oldest read-write `read_ts`, and the snapshot's reads stay exact.
#[test]
fn long_read_only_snapshot_does_not_hold_the_conflict_table() {
    let (e, t, _clock, ids) = sim_engine(
        50,
        reference(EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        }),
    );
    e.gc(); // publishes the bulk load's timestamp as the conflict horizon
    let ro = e.begin_read_only();
    let ro_ts = ro.snapshot().read_ts;
    let before = ro.scan(t).unwrap();
    for round in 0..200i64 {
        let i = usize::try_from(round).unwrap() % ids.len();
        update(&e, t, ids[i], i64::try_from(i).unwrap(), round + 1);
        e.gc();
        // Only the last commit's row and key remain: the read-only pin does not hold them.
        let (rows, keys) = e.conflict_table_len().unwrap();
        assert!(
            rows <= 1 && keys <= 1,
            "round {round}: {rows} rows, {keys} keys"
        );
        assert_eq!(
            e.horizons(),
            Horizons {
                version: ro_ts,
                conflict: e.visible_ts()
            }
        );
    }
    assert_eq!(
        ro.scan(t).unwrap(),
        before,
        "the read-only snapshot is exact"
    );
    assert!(e.version_count(t) > ids.len(), "versions it needs are kept");

    // A read-write transaction holds the conflict horizon: the table grows by the rows
    // written after its read_ts, and shrinks again once it is gone.
    let rw = e.begin();
    let rw_ts = rw.snapshot().read_ts;
    for (i, id) in ids.iter().enumerate().take(20) {
        update(&e, t, *id, i64::try_from(i).unwrap(), -1);
        e.gc();
        assert_eq!(e.horizons().conflict, rw_ts);
        assert_eq!(e.conflict_table_len().unwrap().0, i + 1);
    }
    drop(rw);
    e.gc();
    update(&e, t, ids[0], 0, -2);
    assert!(e.conflict_table_len().unwrap().0 <= 1);
    assert_eq!(ro.scan(t).unwrap(), before, "still exact");
    drop(ro);
    e.gc();
    assert_eq!(e.version_count(t), ids.len(), "one version per row");
}

const LIMIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const NS: std::time::Duration = std::time::Duration::from_nanos(1);

/// Matches `SnapshotTooOld` for `tx`'s snapshot, whatever the horizon.
fn is_too_old<T: std::fmt::Debug>(r: &Result<T, Error>, read_ts: Timestamp) -> bool {
    matches!(r, Err(Error::SnapshotTooOld { requested, .. }) if *requested == read_ts)
}

/// Exit criterion 3 (simulated clock): at age = limit a read-write transaction still works;
/// 1 ns later its next read, write and commit fail with `SnapshotTooOld`.
#[test]
fn read_write_limit_on_reads_writes_and_commit() {
    let (e, t, clock, ids) = sim_engine(
        3,
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    );
    assert_eq!(
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        }
        .pin_policy
        .read_write_limit,
        LIMIT
    );
    // At the limit: everything works.
    let mut tx = e.begin();
    clock.advance(LIMIT);
    assert_eq!(tx.scan(t).unwrap().len(), 3);
    tx.update(t, ids[0], row(0, 1)).unwrap();
    assert!(tx.commit().unwrap().is_some());
    // One nanosecond past it: the next read fails, and so does everything after.
    for op in 0..4 {
        let mut tx = e.begin();
        let read_ts = tx.snapshot().read_ts;
        clock.advance(LIMIT + NS);
        match op {
            0 => assert!(is_too_old(&tx.get(t, ids[1]), read_ts)),
            1 => assert!(is_too_old(&tx.update(t, ids[1], row(1, 9)), read_ts)),
            2 => assert!(is_too_old(&tx.insert(t, row(7, 0)), read_ts)),
            _ => assert!(is_too_old(&tx.delete(t, ids[1]), read_ts)),
        }
        assert!(!tx.has_writes(), "nothing buffered");
        assert!(is_too_old(&tx.scan(t), read_ts), "excluded for good");
        assert!(is_too_old(&tx.table("kv"), read_ts), "catalog reads too");
        assert!(
            is_too_old(&tx.commit(), read_ts),
            "an empty commit checks the age"
        );
    }
    // A write buffered in time, committed too late.
    let mut tx = e.begin();
    tx.update(t, ids[2], row(2, 5)).unwrap();
    clock.advance(LIMIT + NS);
    let read_ts = tx.snapshot().read_ts;
    assert!(is_too_old(&tx.commit(), read_ts));
    // A live read-write transaction with no writes commits to nothing.
    assert_eq!(e.begin().commit(), Ok(None));
    // Read-only transactions have no age limit.
    let ro = e.begin_read_only();
    clock.advance(LIMIT * 4);
    assert_eq!(ro.scan(t).unwrap().len(), 3);
}

/// The age check precedes validation: an expired transaction that would also conflict
/// reports `SnapshotTooOld` (not counted as a conflict).
#[test]
fn expired_commit_that_would_conflict_reports_too_old() {
    let mut cfg = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.test.skip_dml_row_locks = true;
    let (e, t, clock, ids) = sim_engine(2, cfg);
    let mut old = e.begin();
    old.update(t, ids[0], row(0, 1)).unwrap();
    update(&e, t, ids[0], 0, 2); // conflicts with `old`
    let mut fresh = e.begin();
    fresh.update(t, ids[1], row(1, 1)).unwrap();
    clock.advance(LIMIT + NS);
    let read_ts = old.snapshot().read_ts;
    assert!(is_too_old(&old.commit(), read_ts));
    // Precedence among the live: a conflicting live transaction reports the conflict.
    let mut a = e.begin();
    a.update(t, ids[1], row(1, 7)).unwrap();
    update(&e, t, ids[1], 1, 8);
    assert!(matches!(a.commit(), Err(Error::WriteConflict { .. })));
    let _ = fresh; // expired too: dropped without commit
}

/// GC after expiry excludes the pin: both horizons advance and old versions are reclaimed;
/// the excluded transaction's next read fails although it never looked at the clock.
#[test]
fn gc_excludes_expired_read_write_pins() {
    gc_excludes_expired_read_write_pins_on(reference(EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }));
}

/// The same on an LSM table (agent code review of 13b item 7): the horizons, the pin's
/// exclusion and the reads; the physical reclamation is the reference's.
#[test]
fn gc_excludes_expired_read_write_pins_with_lsm() {
    gc_excludes_expired_read_write_pins_on(lsm(EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }));
}

fn gc_excludes_expired_read_write_pins_on(config: EngineConfig) {
    let physical = config.row_storage == rizzdb_txn::RowStorage::Reference;
    let (e, t, clock, ids) = sim_engine(4, config);
    let tx = e.begin();
    let read_ts = tx.snapshot().read_ts;
    for v in 1..=3 {
        update(&e, t, ids[0], 0, v);
    }
    e.gc();
    assert_eq!(e.horizons().conflict, read_ts, "held while young");
    if physical {
        assert_eq!(e.version_count(t), 4 + 3);
    }
    clock.advance(LIMIT + NS);
    let stats = e.gc();
    assert_eq!(
        e.horizons(),
        Horizons {
            version: e.visible_ts(),
            conflict: e.visible_ts()
        }
    );
    assert_eq!(stats.horizon, e.visible_ts());
    if physical {
        assert_eq!(e.version_count(t), 4, "reclaimed");
    }
    assert_eq!(e.pin_count(), 0);
    assert_eq!(
        tx.get(t, ids[0]),
        Err(Error::SnapshotTooOld {
            requested: read_ts,
            horizon: e.visible_ts()
        })
    );
    // A read-only snapshot taken now is not limited.
    let ro = e.begin_read_only();
    clock.advance(LIMIT * 10);
    e.gc();
    assert_eq!(ro.get(t, ids[0]).unwrap(), Some(row(0, 3)));
}

const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);
/// `row(k, v)`'s encoded size: count, two tagged `Int64`s.
const ROW_BYTES: u64 = 4 + 9 + 9;

fn budget(bytes: u64) -> EngineConfig {
    EngineConfig {
        pin_policy: PinPolicy {
            retention_budget: RetentionBudget::Fixed(bytes),
            ..PinPolicy::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

/// Exit criterion 4 (simulated clock): over a fixed budget a 23 h 59 m old read-only
/// snapshot is kept (the guarantee wins: `over_budget`, counter up); at 24 h + 1 ns it is
/// revoked and its next read fails, while its earlier reads were exact.
#[test]
fn read_only_guarantee_then_revocation_over_budget() {
    read_only_guarantee_then_revocation_on(reference(budget(3 * ROW_BYTES)));
}

/// The same on an LSM table (agent code review of 13b item 7): its retained-bytes log decides
/// the budget; the physical reclamation is the reference's.
#[test]
fn read_only_guarantee_then_revocation_over_budget_with_lsm() {
    read_only_guarantee_then_revocation_on(lsm(budget(3 * ROW_BYTES)));
}

fn read_only_guarantee_then_revocation_on(config: EngineConfig) {
    let physical = config.row_storage == rizzdb_txn::RowStorage::Reference;
    let (e, t, clock, ids) = sim_engine(5, config);
    e.gc();
    let ro = e.begin_read_only();
    let read_ts = ro.snapshot().read_ts;
    let before = ro.scan(t).unwrap();
    for (i, id) in ids.iter().enumerate() {
        update(&e, t, *id, i64::try_from(i).unwrap(), 1);
    }
    clock.advance(23 * HOUR + 59 * 60 * std::time::Duration::from_secs(1));
    e.gc();
    let stats = e.retention();
    assert_eq!(stats.retained_bytes, 5 * ROW_BYTES, "five superseded rows");
    assert_eq!(stats.budget, 3 * ROW_BYTES);
    assert!(stats.over_budget, "the guarantee wins");
    assert_eq!((stats.over_budget_passes, stats.revocations), (1, 0));
    assert_eq!(stats.ages.read_only.count, 1);
    assert_eq!(ro.scan(t).unwrap(), before, "kept and exact");
    clock.set(rizzdb_txn::MonoTime(
        u64::try_from((24 * HOUR).as_nanos()).unwrap() + 1,
    ));
    e.gc();
    let stats = e.retention();
    assert!(!stats.over_budget);
    assert_eq!(stats.revocations, 1);
    assert_eq!(stats.retained_bytes, 0);
    assert_eq!(stats.horizons.version, e.visible_ts());
    if physical {
        assert_eq!(e.version_count(t), 5, "its versions are reclaimed");
    }
    assert_eq!(
        ro.scan(t),
        Err(Error::SnapshotTooOld {
            requested: read_ts,
            horizon: e.visible_ts()
        })
    );
    assert!(matches!(
        ro.get(t, ids[0]),
        Err(Error::SnapshotTooOld { .. })
    ));
}

/// Under budget nothing is revoked, however old (the default budget is at least 1 GiB).
#[test]
fn under_budget_nothing_is_revoked() {
    let (e, t, clock, ids) = sim_engine(
        5,
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    );
    let ro = e.begin_read_only();
    let before = ro.scan(t).unwrap();
    for (i, id) in ids.iter().enumerate() {
        update(&e, t, *id, i64::try_from(i).unwrap(), 1);
    }
    clock.advance(48 * HOUR);
    e.gc();
    let stats = e.retention();
    assert_eq!(stats.budget, 1 << 30);
    assert!(!stats.over_budget);
    assert_eq!(stats.revocations, 0);
    assert_eq!(stats.ages.read_only.oldest, 48 * HOUR);
    assert_eq!(ro.scan(t).unwrap(), before);
}

/// A young read-only pin or a maintenance pin at the version horizon blocks the revocation of
/// an older-aged read-only pin above it: revoking that one would free nothing.
#[test]
fn protected_holder_blocks_revocation_above_it() {
    let (e, t, clock, ids) = sim_engine(3, budget(0));
    let anchor = e.begin_read_only(); // keeps the horizon low while the others are taken
    update(&e, t, ids[0], 0, 1);
    let low_ts = e.visible_ts();
    let (_, build_pin, _sub) = e.subscribe_at_current().unwrap(); // maintenance pin at low_ts
    update(&e, t, ids[1], 1, 1);
    let old_above = e.begin_read_only(); // old: created at time 0
    update(&e, t, ids[2], 2, 1);
    clock.advance(25 * HOUR);
    drop(anchor);
    e.gc();
    assert_eq!(e.horizons().version, low_ts, "held by the build pin");
    assert!(e.retention().over_budget);
    assert!(
        old_above.scan(t).is_ok(),
        "not revoked above a maintenance pin"
    );
    // The same with a young read-only pin at the horizon instead.
    let young = e.read_at(low_ts).unwrap();
    drop(build_pin);
    e.gc();
    assert_eq!(e.horizons().version, low_ts, "held by the young pin");
    assert!(old_above.scan(t).is_ok(), "not revoked above a young pin");
    assert_eq!(e.retention().revocations, 0);
    // Once the young pin is gone, the old one holds the horizon and is revoked.
    drop(young);
    e.gc();
    assert!(old_above.scan(t).is_err());
    assert_eq!(e.retention().revocations, 1);
}

// The asynchronous cancellation of compaction builds (ADR-0016 amendment 9) is
// tested in `src/projection_tests.rs` (it needs a hook at a chunk boundary of the build).

/// Review finding 1: GC of a single hot row with many versions holds the authority lock for
/// at most `work_batch` versions, even when an old pin released while a younger one stays
/// makes a long prefix of the chain reclaimable at once; reads at the young pin stay exact.
#[test]
fn gc_of_a_hot_row_is_bounded_per_hold() {
    let (e, t) = engine_with(reference(EngineConfig {
        lock_stats: true,
        test: TestHooks {
            work_batch: 7,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }));
    let mut tx = e.begin();
    let id = tx.insert(t, row(1, 0)).unwrap();
    tx.commit().unwrap();
    let old = e.begin_read_only();
    for v in 1..=100 {
        update(&e, t, id, 1, v);
    }
    let young = e.begin_read_only();
    for v in 101..=200 {
        update(&e, t, id, 1, v);
    }
    assert_eq!(e.version_count(t), 201);
    e.gc(); // the old pin holds everything
    assert_eq!(e.version_count(t), 201);
    drop(old);
    let stats = e.gc();
    assert_eq!(
        stats.versions_removed, 100,
        "all but the version visible at the young pin"
    );
    assert_eq!(e.version_count(t), 101);
    assert_eq!(young.get(t, id).unwrap(), Some(row(1, 100)));
    let locks: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
    assert_eq!(locks[&rizzdb_txn::LockClass::Authority].max_work, 7);
    drop(young);
    e.gc();
    assert_eq!(e.version_count(t), 1);
}

/// Long-snapshot bitmap dirty-set handling (ADR-0017):
/// 1. Under a stationary `version_horizon`, repeated `maintain()` steps do not spin in
///    `size_prunes` once unpruned entries at or below that horizon have been handled.
/// 2. `INSERT`-only workloads include dirty-set entries in `(version_horizon, conflict_horizon]`
///    in `RetentionStats::retained_bytes`, revoking expired-guarantee read-only snapshots over
///    `retention_budget` even with zero superseded row versions.
/// 3. Under a protected read-only snapshot, exceeding `EngineConfig::max_index_dirty_bytes` sheds
///    `D` up to `visible_ts` (`dirty_shed_prunes > 0`), keeping the protected snapshot alive and
///    exact via table fallback while fresh snapshots remain bitmap-index covered.
#[test]
fn stationary_horizon_skips_redundant_bitmap_size_prunes() {
    use rizzdb_txn::{Lifecycle, Step};

    let (e, t) = engine_with(lsm(EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }));
    let (idx, _) = e.create_index("kv_v", t, ColumnId::new(1)).unwrap();
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));

    // Dirty 4 rows before the snapshot pin, then pin `held` and insert 4,200 more rows so
    // `|D_0| > 4,096` (`PRUNE_TRIGGER_MIN`).
    {
        let mut tx = e.begin();
        for k in 0..4 {
            tx.insert(t, row(k, 1)).unwrap();
        }
        tx.commit().unwrap();
    }
    let held = e.begin_read_only();
    e.gc(); // prunes `<= held` once and sets `pruned_through[0] = held.read_ts`
    for batch in 0..21 {
        let mut tx = e.begin();
        for i in 0..200 {
            let k = 4 + batch * 200 + i;
            tx.insert(t, row(k, k % 17)).unwrap();
        }
        tx.commit().unwrap();
    }

    // Drain LSM storage work first so `e.maintain()` tests only representation maintenance.
    e.checkpoint_flushing().unwrap();
    while e.maintain_storage() {}

    let size_before = e
        .index_stats()
        .size_prunes
        .load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..8 {
        assert_eq!(e.maintain(), Step::Idle);
    }
    assert_eq!(
        e.index_stats()
            .size_prunes
            .load(std::sync::atomic::Ordering::Relaxed),
        size_before,
        "stationary version_horizon must not spin in redundant size_prunes"
    );

    drop(held);
    e.gc();
    while e.maintain() == Step::Progress {}
    e.check_bitmap_index_fresh(idx).unwrap();
}

#[test]
fn insert_only_bitmap_dirty_set_revokes_expired_snapshot_over_retention_budget() {
    use rizzdb_txn::{Lifecycle, Step};

    let clock = SimClock::new();
    let cfg = lsm(EngineConfig {
        clock: clock.clone(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        pin_policy: PinPolicy {
            read_write_limit: std::time::Duration::from_secs(900),
            read_only_guarantee: std::time::Duration::from_secs(60),
            retention_budget: RetentionBudget::Fixed(20 * 224),
        },
        ..EngineConfig::default()
    });
    let (e, t) = engine_with(cfg);
    let (idx, _) = e.create_index("kv_v", t, ColumnId::new(1)).unwrap();
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));

    let old_ro = e.begin_read_only();
    // INSERT-only: zero superseded row versions in the LSM authority, 40 dirty rows in `D`.
    {
        let mut tx = e.begin();
        for k in 0..40 {
            tx.insert(t, row(k, k % 5)).unwrap();
        }
        tx.commit().unwrap();
    }

    let before_gc = e.retention();
    assert_eq!(before_gc.retained_bytes, 40 * 224);
    assert!(before_gc.retained_bytes > before_gc.budget);

    // Within the 60s guarantee: `old_ro` is protected.
    clock.advance(std::time::Duration::from_secs(30));
    e.gc();
    let mid = e.retention();
    assert!(mid.over_budget);
    assert_eq!(mid.revocations, 0);
    assert!(old_ro.scan(t).unwrap().is_empty());

    // Past the 60s guarantee: `gc()` revokes `old_ro` and prunes `D` down to zero.
    clock.advance(std::time::Duration::from_secs(31));
    e.gc();
    let after = e.retention();
    assert!(!after.over_budget);
    assert_eq!(after.revocations, 1);
    assert_eq!(after.retained_bytes, 0);
    assert!(matches!(old_ro.scan(t), Err(Error::SnapshotTooOld { .. })));
    e.check_bitmap_index_fresh(idx).unwrap();
}

#[test]
fn protected_snapshot_sheds_bitmap_dirty_set_above_max_index_dirty_bytes() {
    use rizzdb_txn::{Lifecycle, Step};

    let clock = SimClock::new();
    let cfg = lsm(EngineConfig {
        clock,
        maintenance: rizzdb_txn::Maintenance::Manual,
        max_index_dirty_bytes: 8 * 1024,
        ..EngineConfig::default()
    });
    let (e, t) = engine_with(cfg);
    {
        let mut tx = e.begin();
        for k in 0..8 {
            tx.insert(t, row(k, 100)).unwrap();
        }
        tx.commit().unwrap();
    }
    let (idx, _) = e.create_index("kv_v", t, ColumnId::new(1)).unwrap();
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));

    // Without any held snapshot below `visible_ts`, exceeding `max_index_dirty_bytes` before `gc()`
    // runs must prune at the live `horizons.version` (`dirty_shed_prunes == 0`) while keeping a
    // snapshot taken right after those writes covered.
    {
        let mut tx = e.begin();
        for k in 8..120 {
            tx.insert(t, row(k, k % 7)).unwrap();
        }
        tx.commit().unwrap();
    }
    let active_ro = e.begin_read_only();
    while e.maintain() == Step::Progress {}
    assert_eq!(
        e.index_stats()
            .dirty_shed_prunes
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "live-horizon pruning sufficed without shedding past active_ro"
    );
    assert_eq!(
        active_ro
            .index_lookup(idx, &Value::Int64(100))
            .unwrap()
            .len(),
        8
    );
    drop(active_ro);

    // Protected read-only snapshot (age 0 << 24h `read_only_guarantee`).
    let protected_ro = e.begin_read_only();
    let before_rows = protected_ro.scan(t).unwrap();
    assert_eq!(before_rows.len(), 120);

    // Push `dirty_bytes` well past `8 KiB` while `protected_ro` holds `version_horizon`.
    {
        let mut tx = e.begin();
        for k in 120..340 {
            tx.insert(t, row(k, k % 7)).unwrap();
        }
        tx.commit().unwrap();
    }

    assert_eq!(e.maintain(), Step::Progress);
    while e.maintain() == Step::Progress {}

    assert!(
        e.index_stats()
            .dirty_shed_prunes
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1,
        "expected dirty_shed_prunes >= 1, got {:?}",
        e.index_stats()
    );
    assert_eq!(
        e.retention().revocations,
        0,
        "protected snapshot stays live"
    );
    assert_eq!(
        protected_ro.scan(t).unwrap(),
        before_rows,
        "protected snapshot still reads exact pre-shed table state"
    );
    assert!(
        matches!(
            protected_ro.index_lookup(idx, &Value::Int64(100)),
            Err(Error::NotCovered { .. })
        ),
        "protected snapshot below raised IndexRoot::lower falls back via NotCovered"
    );

    // Fresh snapshots remain bitmap-index covered and `D` is completely clean.
    let fresh_ro = e.begin_read_only();
    assert_eq!(
        fresh_ro
            .index_lookup(idx, &Value::Int64(100))
            .unwrap()
            .len(),
        8
    );
    e.check_bitmap_index_fresh(idx).unwrap();
    assert_eq!(
        e.maintain(),
        Step::Idle,
        "no further shedding once D is clean"
    );
}
