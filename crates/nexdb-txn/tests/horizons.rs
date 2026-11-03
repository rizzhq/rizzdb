//! Phase 10: transaction kinds, the two horizons, the read-write age limit and the read-only
//! guarantee (Phase 10 spec, exit criteria 1–4).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, Horizons, SimClock};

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
        primary_key: ColumnId::ZERO,
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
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
    let (e, t, _clock, ids) = sim_engine(50, EngineConfig::default());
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
    let (e, t, clock, ids) = sim_engine(3, EngineConfig::default());
    assert_eq!(EngineConfig::default().pin_policy.read_write_limit, LIMIT);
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
    let (e, t, clock, ids) = sim_engine(2, EngineConfig::default());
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
    let (e, t, clock, ids) = sim_engine(4, EngineConfig::default());
    let tx = e.begin();
    let read_ts = tx.snapshot().read_ts;
    for v in 1..=3 {
        update(&e, t, ids[0], 0, v);
    }
    e.gc();
    assert_eq!(e.horizons().conflict, read_ts, "held while young");
    assert_eq!(e.version_count(t), 4 + 3);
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
    assert_eq!(e.version_count(t), 4, "reclaimed");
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
