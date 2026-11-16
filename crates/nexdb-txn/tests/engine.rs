//! Engine unit tests (Phase 2 spec, work items 3–4).

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, Row, TableDefInput, TableId, Timestamp,
    Value,
};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::Model;
use nexdb_model::history::{HistoryConfig, execute, generate};
use nexdb_txn::{Engine, EngineConfig, TestHooks};

fn kv(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: &str) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(v)])
}

fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        ..EngineConfig::default()
    }
}

/// Tests of the reference authority's physical GC and chunking (version counts, GC steps per
/// hold) pin it (Phase 13b item 7).
fn reference() -> EngineConfig {
    EngineConfig {
        row_storage: nexdb_txn::RowStorage::Reference,
        ..config()
    }
}

fn reference_engine(vfs: &SimVfs) -> (Engine, TableId) {
    let e = Engine::create(Arc::new(vfs.clone()), reference()).unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    (e, t)
}

fn engine(vfs: &SimVfs) -> (Engine, TableId) {
    let e = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    (e, t)
}

/// Phase 22 review (M2): a key its column's type does not admit (another P0 type, a new
/// type, NULL) is `TypeMismatch` on reference and LSM tables, never a panic in the key
/// encoding.
#[test]
fn get_by_pk_rejects_keys_of_another_type() {
    for cfg in [reference(), config()] {
        let lsm = cfg.row_storage != nexdb_txn::RowStorage::Reference;
        let e = Engine::create(Arc::new(SimVfs::new(1)), cfg).unwrap();
        let (t, _) = e.create_table(kv("kv")).unwrap();
        let mut tx = e.begin();
        tx.insert(t, row(1, "a")).unwrap();
        tx.commit().unwrap();
        let tx = e.begin();
        for key in [
            Value::date_days(1).unwrap(),
            Value::float(1.0),
            Value::text("1"),
        ] {
            assert_eq!(
                tx.get_by_pk(t, std::slice::from_ref(&key)),
                Err(Error::TypeMismatch {
                    column: ColumnId::ZERO
                }),
                "{key:?}, lsm {lsm}"
            );
        }
        // Phase 22: NULL and a key of another arity (`Key::encode`'s errors).
        assert_eq!(
            tx.get_by_pk(t, &[Value::Null]),
            Err(Error::NullViolation {
                column: ColumnId::ZERO
            })
        );
        for key in [&[][..], &[Value::Int64(1), Value::Int64(2)][..]] {
            assert!(matches!(
                tx.get_by_pk(t, key),
                Err(Error::ArityMismatch { expected: 1, .. })
            ));
        }
        assert!(tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().is_some());
    }
}

#[test]
fn create_table_rules() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    assert_eq!(t, TableId::ZERO);
    assert_eq!(e.visible_ts(), Timestamp::new(1));
    assert_eq!(
        e.create_table(kv("kv")),
        Err(Error::TableExists {
            name: "kv".to_owned()
        })
    );
    let mut bad = kv("kv");
    bad.primary_key = vec![ColumnId::new(1)];
    assert!(
        matches!(e.create_table(bad), Err(Error::InvalidSchema { .. })),
        "validation before name check"
    );
    assert_eq!(
        e.visible_ts(),
        Timestamp::new(1),
        "failed DDL consumes no timestamp"
    );
    let old = e.begin();
    let (t2, ts) = e.create_table(kv("later")).unwrap();
    assert_eq!((t2, ts), (TableId::new(1), Timestamp::new(2)));
    assert_eq!(
        old.table("later"),
        Err(Error::UnknownTableName {
            name: "later".to_owned()
        })
    );
    assert_eq!(e.begin().table("later"), Ok(t2));
}

#[test]
fn commit_publishes_atomically_and_conflicts() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "a")).unwrap();
    let b = tx.insert(t, row(2, "b")).unwrap();
    let before = e.begin();
    assert_eq!(tx.commit(), Ok(Some(Timestamp::new(2))));
    assert!(before.scan(t).unwrap().is_empty());
    assert_eq!(
        e.begin().scan(t).unwrap(),
        vec![(a, row(1, "a")), (b, row(2, "b"))]
    );

    let mut x = e.begin();
    let mut y = e.begin();
    x.update(t, a, row(1, "x")).unwrap();
    y.update(t, a, row(1, "y")).unwrap();
    y.insert(t, row(9, "y")).unwrap();
    x.commit().unwrap();
    assert_eq!(
        y.commit(),
        Err(Error::WriteConflict {
            table: t,
            target: ConflictTarget::Row(a)
        })
    );

    let mut x = e.begin();
    let mut y = e.begin();
    x.insert(t, row(7, "x")).unwrap();
    y.insert(t, row(7, "y")).unwrap();
    x.commit().unwrap();
    assert_eq!(
        y.commit(),
        Err(Error::WriteConflict {
            table: t,
            target: ConflictTarget::Key(
                nexdb_core::Key::encode_typed(&[DataType::Int64], &[Value::Int64(7)]).unwrap()
            )
        })
    );

    let reader = e.begin();
    assert_eq!(reader.commit(), Ok(None));
    drop(before);
    assert_eq!(e.pin_count(), 0, "every transaction released its pin");
}

#[test]
fn transaction_too_large_does_not_poison() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    tx.insert(t, row(1, &"x".repeat(17 * 1024 * 1024))).unwrap();
    assert!(matches!(
        tx.commit(),
        Err(Error::TransactionTooLarge { .. })
    ));
    assert!(!e.poisoned());
    assert_eq!(e.visible_ts(), Timestamp::new(1));
    let mut tx = e.begin();
    tx.insert(t, row(1, "ok")).unwrap();
    assert_eq!(tx.commit(), Ok(Some(Timestamp::new(2))));
}

#[test]
fn failed_fsync_poisons_writes_but_not_reads() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    tx.insert(t, row(1, "a")).unwrap();
    tx.commit().unwrap();
    vfs.fail_syncs(1.0);
    let mut tx = e.begin();
    tx.insert(t, row(2, "b")).unwrap();
    assert_eq!(tx.commit(), Err(Error::CommitOutcomeUnknown));
    vfs.clear_faults();
    assert!(e.poisoned());
    let mut tx = e.begin();
    tx.insert(t, row(3, "c")).unwrap();
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert_eq!(e.create_table(kv("x")), Err(Error::Poisoned));
    assert_eq!(e.checkpoint(), Err(Error::Poisoned));
    assert_eq!(e.begin().scan(t).unwrap().len(), 1, "reads still work");
    assert_eq!(e.read_at(e.visible_ts()).unwrap().scan(t).unwrap().len(), 1);
    assert_eq!(e.gc().horizon, e.visible_ts());
}

#[test]
fn recovery_rebuilds_versions_catalog_and_counters() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "a")).unwrap();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    let mut tx = e.begin();
    tx.delete(t, a).unwrap();
    let b = tx.insert(t, row(1, "b")).unwrap();
    tx.commit().unwrap();
    let (t2, _) = e.create_table(kv("second")).unwrap();
    let expected = e.begin().scan(t).unwrap();
    let visible = e.visible_ts();
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(5)), config()).unwrap();
    assert_eq!(e.visible_ts(), visible);
    assert_eq!(e.begin().scan(t).unwrap(), expected);
    assert_eq!(e.begin().table("second"), Ok(t2));
    let mut tx = e.begin();
    let c = tx.insert(t, row(2, "c")).unwrap();
    assert!(c.sequence > b.sequence, "sequences continue after recovery");
    assert_eq!(
        tx.get_by_pk(t, &[Value::Int64(1)]).unwrap(),
        Some((b, row(1, "b")))
    );
}

#[test]
fn histories_match_the_model() {
    for seed in 0..200 {
        let ops = generate(
            seed,
            &HistoryConfig {
                gc_ratio: 0.05,
                ..HistoryConfig::default()
            },
        );
        let expected = execute(&mut Model::new(), &ops);
        let e = Engine::create(Arc::new(SimVfs::new(seed)), config()).unwrap();
        let actual = execute(&mut common::EngineTarget::new(&e), &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "seed {seed}, op {i}: {:?}", ops[i]);
        }
    }
}

#[test]
fn gc_without_pins_keeps_one_version_per_live_row() {
    let vfs = SimVfs::new(1);
    let (e, t) = reference_engine(&vfs);
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "a")).unwrap();
    let b = tx.insert(t, row(2, "b")).unwrap();
    tx.commit().unwrap();
    for v in ["x", "y", "z"] {
        let mut tx = e.begin();
        tx.update(t, a, row(1, v)).unwrap();
        tx.commit().unwrap();
    }
    let mut tx = e.begin();
    tx.delete(t, b).unwrap();
    tx.commit().unwrap();
    assert_eq!(e.version_count(t), 6);
    let stats = e.gc();
    assert_eq!((stats.versions_removed, stats.rows_removed), (5, 1));
    assert_eq!(e.version_count(t), 1);
    assert_eq!(
        e.key_index_len(t),
        1,
        "the deleted row's key left the key index"
    );
    // The deleted row is gone from the key index: its key can be inserted again without
    // a stale row interfering.
    let mut tx = e.begin();
    let b2 = tx.insert(t, row(2, "again")).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        e.begin().get_by_pk(t, &[Value::Int64(2)]).unwrap(),
        Some((b2, row(2, "again")))
    );
}

#[test]
fn pinned_snapshots_survive_gc_and_later_commits() {
    let vfs = SimVfs::new(1);
    let (e, t) = reference_engine(&vfs);
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "v1")).unwrap();
    tx.commit().unwrap();
    let old = e.read_at(e.visible_ts()).unwrap();
    let before = old.scan(t).unwrap();
    for v in ["v2", "v3"] {
        let mut tx = e.begin();
        tx.update(t, a, row(1, v)).unwrap();
        tx.commit().unwrap();
        e.gc();
        assert_eq!(old.scan(t).unwrap(), before, "pinned snapshot unchanged");
    }
    assert_eq!(
        e.version_count(t),
        3,
        "versions newer than the pin are kept"
    );
    let pinned_ts = old.snapshot().read_ts;
    drop(old);
    e.gc();
    assert_eq!(e.version_count(t), 1);
    assert_eq!(
        e.read_at(pinned_ts).unwrap_err(),
        Error::SnapshotTooOld {
            requested: pinned_ts,
            horizon: e.visible_ts()
        }
    );
    assert!(matches!(
        e.read_at(Timestamp::new(99)),
        Err(Error::SnapshotInFuture { .. })
    ));
}

#[test]
fn open_transaction_pins_the_horizon() {
    let vfs = SimVfs::new(1);
    let (e, t) = reference_engine(&vfs);
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "v1")).unwrap();
    tx.commit().unwrap();
    let reader = e.begin();
    let mut tx = e.begin();
    tx.delete(t, a).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        e.gc().rows_removed,
        0,
        "an open transaction still sees the row"
    );
    assert_eq!(reader.get(t, a).unwrap(), Some(row(1, "v1")));
    drop(reader);
    assert_eq!(e.gc().rows_removed, 1);
}

#[test]
fn scan_range_edges_and_overlay() {
    use nexdb_core::KeyRange;
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    let ids: Vec<_> = [5, 1, 3, 7]
        .iter()
        .map(|k| tx.insert(t, row(*k, "c")).unwrap())
        .collect();
    tx.commit().unwrap();
    let r = |l: std::ops::Bound<i64>, u: std::ops::Bound<i64>| {
        nexdb_model::history::value_range(l.map(Value::Int64), u.map(Value::Int64))
    };
    let keys = |rows: Vec<(nexdb_core::RowId, Row)>| {
        rows.iter()
            .map(|(_, r)| r.values()[0].clone())
            .collect::<Vec<_>>()
    };
    let mut tx = e.begin();
    tx.delete(t, ids[2]).unwrap(); // key 3
    let four = tx.insert(t, row(4, "new")).unwrap();
    tx.update(t, ids[0], row(5, "upd")).unwrap();
    let got = tx.scan_range(t, &r(Excluded(1), Included(5))).unwrap();
    assert_eq!(
        keys(got.clone()),
        vec![Value::Int64(4), Value::Int64(5)],
        "own delete removed, own insert added, key order"
    );
    assert_eq!(got[0].0, four);
    assert_eq!(got[1].1, row(5, "upd"));
    for (l, u) in [
        (Included(5), Excluded(5)),
        (Excluded(5), Included(5)),
        (Excluded(5), Excluded(5)),
        (Included(7), Included(3)),
    ] {
        assert_eq!(tx.scan_range(t, &r(l, u)).unwrap(), vec![], "{l:?}..{u:?}");
    }
    assert_eq!(
        keys(tx.scan_range(t, &r(Included(5), Included(5))).unwrap()),
        vec![Value::Int64(5)]
    );
    assert_eq!(
        keys(tx.scan_range(t, &r(Unbounded, Excluded(-1))).unwrap()),
        Vec::<Value>::new()
    );
    assert_eq!(
        tx.scan_range(t, &r(Included(-100), Unbounded))
            .unwrap()
            .len(),
        4
    );
    // Phase 22: bounds are checked when the range is encoded (`KeyRange::from_values`).
    let def = tx.table_def(t).unwrap();
    assert_eq!(
        KeyRange::from_values(&def, Included(&[Value::Null]), Unbounded),
        Err(Error::NullViolation {
            column: ColumnId::ZERO
        })
    );
    assert_eq!(
        KeyRange::from_values(&def, Included(&[Value::text("x")]), Unbounded),
        Err(Error::TypeMismatch {
            column: ColumnId::ZERO
        })
    );
    let missing = TableId::new(7);
    assert_eq!(
        tx.scan_range(missing, &KeyRange::all()),
        Err(Error::UnknownTable { table: missing })
    );
}

#[test]
fn coverage_is_tracked_from_what_the_store_did() {
    use nexdb_core::SnapshotInterval;
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let interval = |l, u| {
        Some(SnapshotInterval {
            lower: Timestamp::new(l),
            upper: Timestamp::new(u),
        })
    };
    assert_eq!(e.coverage(t), interval(1, 1), "from creation");
    let mut pin = None;
    for k in 0..3 {
        let mut tx = e.begin();
        tx.insert(t, row(k, "x")).unwrap();
        tx.commit().unwrap();
        if k == 0 {
            pin = Some(e.read_at(Timestamp::new(2)).unwrap());
        }
    }
    let _ = e.begin().scan(t).unwrap();
    assert_eq!(
        e.coverage(t),
        interval(1, 4),
        "reads change nothing; upper follows commits"
    );
    assert_eq!(e.horizon(), Timestamp::new(2), "the pin holds the horizon");
    assert_eq!(e.gc().horizon, Timestamp::new(2));
    assert_eq!(
        e.coverage(t),
        interval(2, 4),
        "lower is exactly the horizon GC used"
    );
    drop(pin);
    e.gc();
    assert_eq!(e.coverage(t), interval(4, 4));
    assert_eq!(e.coverage(TableId::new(5)), None);
    let (t2, created) = e.create_table(kv("second")).unwrap();
    assert_eq!(
        e.coverage(t2),
        Some(SnapshotInterval {
            lower: created,
            upper: created
        }),
        "a later table starts at its own creation"
    );
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), config()).unwrap();
    assert_eq!(
        e.coverage(t),
        interval(5, 5),
        "after recovery only the latest versions exist"
    );
}

#[test]
fn oversized_create_table_is_rejected_without_poisoning() {
    let vfs = SimVfs::new(1);
    let (e, _) = engine(&vfs);
    let huge = kv(&"x".repeat(17 * 1024 * 1024));
    assert!(matches!(
        e.create_table(huge),
        Err(Error::TransactionTooLarge { .. })
    ));
    assert!(!e.poisoned());
    assert!(e.create_table(kv("small")).is_ok());
}

#[test]
fn commit_from_a_snapshot_older_than_ddl() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut tx = e.begin();
    tx.insert(t, row(1, "a")).unwrap();
    e.create_table(kv("b")).unwrap();
    assert_eq!(
        tx.commit(),
        Ok(Some(Timestamp::new(3))),
        "record carries the current catalog version"
    );
    assert!(!e.poisoned());
}

#[test]
fn commits_after_recovery_use_fresh_ids() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let mut max_txn = 0;
    for k in 0..3 {
        let mut tx = e.begin();
        max_txn = max_txn.max(tx.txn_id().get());
        tx.insert(t, row(k, "a")).unwrap();
        tx.commit().unwrap();
    }
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(2)), config()).unwrap();
    let mut tx = e.begin();
    assert!(
        tx.txn_id().get() > max_txn,
        "TxnIds in durable records are not reused"
    );
    tx.insert(t, row(9, "after")).unwrap();
    assert_eq!(tx.commit(), Ok(Some(Timestamp::new(5))));
    let (t2, _) = e.create_table(kv("after_recovery")).unwrap();
    let mut tx = e.begin();
    tx.insert(t2, row(1, "x")).unwrap();
    assert!(tx.commit().unwrap().is_some());
}

#[test]
fn create_projection_rules_and_recovery() {
    use nexdb_core::ProjectionId;
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let old = e.begin();
    assert_eq!(
        e.create_projection("p", TableId::new(9), vec![ColumnId::ZERO]),
        Err(Error::UnknownTable {
            table: TableId::new(9)
        })
    );
    assert!(matches!(
        e.create_projection("p", t, vec![]),
        Err(Error::InvalidSchema { .. })
    ));
    assert_eq!(
        e.create_projection("p", t, vec![ColumnId::new(1), ColumnId::ZERO]),
        Ok((ProjectionId::ZERO, Timestamp::new(2)))
    );
    assert_eq!(
        e.create_projection("p", t, vec![ColumnId::ZERO]),
        Err(Error::TableExists {
            name: "p".to_owned()
        })
    );
    assert_eq!(old.projection("p"), None, "invisible to older snapshots");
    assert_eq!(e.begin().projection("p"), Some(ProjectionId::ZERO));
    let (t2, _) = e.create_table(kv("second")).unwrap();
    let (p2, _) = e.create_projection("q", t2, vec![ColumnId::ZERO]).unwrap();
    let mut tx = e.begin();
    tx.insert(t, row(1, "a")).unwrap();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), config()).unwrap();
    let tx = e.begin();
    assert_eq!(
        (tx.projection("p"), tx.projection("q")),
        (Some(ProjectionId::ZERO), Some(p2))
    );
    assert_eq!(tx.table("second"), Ok(t2));
    let mut tx = e.begin();
    tx.insert(t2, row(1, "b")).unwrap();
    assert!(
        tx.commit().unwrap().is_some(),
        "catalog version after recovery matches the durable state"
    );
}

#[test]
fn commit_stream_delivers_dense_records_and_disconnects_when_full() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            stream_capacity: 3,
            ..config()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    let (tb, pin, sub) = e.subscribe_at_current().unwrap();
    assert_eq!(tb, Timestamp::new(1));
    assert_eq!(pin.ts(), tb);
    for k in 0..2 {
        let mut tx = e.begin();
        tx.insert(t, row(k, "a")).unwrap();
        tx.commit().unwrap();
    }
    e.create_projection("p", t, vec![ColumnId::ZERO]).unwrap();
    let got: Vec<u64> = sub.take(10).iter().map(|r| r.commit_ts().get()).collect();
    assert_eq!(got, vec![2, 3, 4], "commits and DDL, dense from Tb + 1");
    for k in 10..14 {
        let mut tx = e.begin();
        tx.insert(t, row(k, "a")).unwrap();
        tx.commit().unwrap();
    }
    assert!(
        sub.disconnected(),
        "a full queue disconnects instead of blocking the committer"
    );
    assert!(sub.take(10).is_empty());
    let mut tx = e.begin();
    tx.insert(t, row(99, "a")).unwrap();
    assert!(
        tx.commit().unwrap().is_some(),
        "commits continue after the disconnect"
    );
}

#[test]
fn engine_with_thread_executor_shuts_down_cleanly() {
    use nexdb_txn::ThreadExecutor;
    let executor = ThreadExecutor::new();
    let vfs = SimVfs::new(1);
    let e = Engine::create(
        Arc::new(vfs),
        EngineConfig {
            executor: Some(executor.clone()),
            ..config()
        },
    )
    .unwrap();
    e.create_table(kv("kv")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    drop(e);
    assert!(executor.panics().is_empty());
}

/// Phase 8 exit criterion 5: per lock class, holds, the maximum hold and the maximum work per
/// hold are recorded (GC rows, keep-set rows); nothing with recording off. Since Phase 10, holds
/// inside the commit section report no work.
#[test]
fn lock_stats_cover_every_class() {
    use nexdb_txn::LockClass;
    for enabled in [true, false] {
        let vfs = SimVfs::new(1);
        let e = Engine::create(
            Arc::new(vfs.clone()),
            EngineConfig {
                lock_stats: enabled,
                ..config()
            },
        )
        .unwrap();
        let (t, _) = e.create_table(kv("kv")).unwrap();
        e.create_projection("p", t, vec![ColumnId::ZERO]).unwrap();
        e.create_index("i", t, ColumnId::ZERO).unwrap();
        let mut tx = e.begin();
        for k in 0..50 {
            tx.insert(t, row(k, "x")).unwrap();
        }
        tx.commit().unwrap();
        e.maintain();
        e.maintain();
        let _ = e.begin().scan(t).unwrap();
        e.gc();
        e.checkpoint().unwrap();
        let stats: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
        assert_eq!(stats.len(), LockClass::ALL.len());
        if !enabled {
            assert!(stats.values().all(|s| s.count == 0), "{stats:#?}");
            continue;
        }
        for (class, s) in &stats {
            if *class == LockClass::Lsm {
                // No LSM table here (`RowStorage::Reference`): covered by
                // `tests/lsm.rs::lsm_holds_are_recorded`.
                continue;
            }
            assert!(s.count > 0, "{class:?} recorded no hold");
            assert_eq!(s.histogram.iter().sum::<u64>(), s.count, "{class:?}");
            assert!(s.hold_max >= s.hold_quantile(0.5), "{class:?}");
        }
        assert!(
            stats[&LockClass::Authority].max_work >= 50,
            "scan, GC, keep-set rows"
        );
        assert_eq!(
            stats[&LockClass::Commit].max_work,
            0,
            "the commit section reports no work (ADR 0019 amendment 2)"
        );
    }
}

/// Phase 10 (part of exit criterion 9): with `work_batch = 7`, reads and builds hold the
/// authority lock for at most 7 items: chunked scans, key ranges, point and key reads.
#[test]
fn chunked_reads_respect_work_batch() {
    use nexdb_txn::LockClass;
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            lock_stats: true,
            test: TestHooks {
                work_batch: 7,
                ..reference().test
            },
            ..reference()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    let mut tx = e.begin();
    for k in 0..50 {
        tx.insert(t, row(k, "x")).unwrap();
    }
    tx.commit().unwrap();
    e.create_projection("p", t, vec![ColumnId::ZERO]).unwrap();
    e.create_index("i", t, ColumnId::ZERO).unwrap();
    e.maintain();
    let ro = e.begin_read_only();
    assert_eq!(ro.scan(t).unwrap().len(), 50);
    let all =
        nexdb_model::history::value_range(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
    assert_eq!(ro.scan_range(t, &all).unwrap().len(), 50);
    assert!(ro.get_by_pk(t, &[Value::Int64(3)]).unwrap().is_some());
    let mut tx = e.begin();
    assert_eq!(
        tx.insert(t, row(3, "dup")),
        Err(Error::DuplicateKey { table: t })
    );
    tx.insert(t, row(99, "new")).unwrap();
    tx.commit().unwrap();
    let stats: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
    let authority = &stats[&LockClass::Authority];
    assert_eq!(authority.max_work, 7, "full chunks of 7");
}

/// Phase 10 item 4: authority GC runs in steps of at most `work_batch` change-list entries,
/// one hold each, and a complete pass reclaims everything below the horizon.
#[test]
fn gc_steps_respect_work_batch() {
    use nexdb_txn::LockClass;
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            lock_stats: true,
            test: TestHooks {
                work_batch: 7,
                ..reference().test
            },
            ..reference()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    let mut tx = e.begin();
    let ids: Vec<_> = (0..50)
        .map(|k| tx.insert(t, row(k, "a")).unwrap())
        .collect();
    tx.commit().unwrap();
    for v in ["b", "c"] {
        let mut tx = e.begin();
        for (k, id) in ids.iter().enumerate() {
            tx.update(t, *id, row(i64::try_from(k).unwrap(), v))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    assert_eq!(e.version_count(t), 150);
    let stats = e.gc();
    assert_eq!((stats.versions_removed, stats.rows_removed), (100, 0));
    assert_eq!(e.version_count(t), 50);
    let locks: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
    assert_eq!(
        locks[&LockClass::Authority].max_work,
        7,
        "full GC steps of 7"
    );
}

/// Code review of Phase 13b items 2a, 2b and 8 (L2): a commit that fails in validation
/// attributes its section time to `validate`, not to `publication`.
#[test]
fn a_failed_validation_is_validate_time_in_the_anatomy() {
    use nexdb_txn::anatomy::{CommitPhase, SectionKind};
    let config = EngineConfig {
        lock_stats: true,
        ..config()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    let (t, _) = e.create_table(kv("kv")).unwrap();
    let mut tx = e.begin();
    let a = tx.insert(t, row(1, "a")).unwrap();
    tx.commit().unwrap();
    let mut x = e.begin();
    let mut y = e.begin();
    x.update(t, a, row(1, "x")).unwrap();
    y.update(t, a, row(1, "y")).unwrap();
    x.commit().unwrap();
    e.take_anatomy_window();
    assert!(matches!(y.commit(), Err(Error::WriteConflict { .. })));
    let w = e.take_anatomy_window();
    assert_eq!(w.holds, 1, "{w:?}");
    let hold = w.longest.unwrap();
    assert_eq!(hold.kind, SectionKind::Commit);
    assert!(hold.phases[CommitPhase::Validate as usize] > std::time::Duration::ZERO);
    assert_eq!(
        hold.phases[CommitPhase::Publication as usize],
        std::time::Duration::ZERO,
        "{hold:?}"
    );
}

/// Phase 20 (ADR 0023 decisions 1 and 4): an `Async` commit returns visible (read-your-writes)
/// but possibly not durable; `assigned_ts` covers it; `Engine::sync` makes it durable and
/// returns `durable_ts`; a `Sync` commit returns durable; DDL drains.
#[test]
fn async_commits_are_visible_and_sync_makes_them_durable() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
    let (t, created) = e.create_table(kv("t")).unwrap();
    assert_eq!((e.assigned_ts(), e.durable_ts()), (created, created));
    let mut tx = e.begin();
    assert_eq!(tx.durability(), nexdb_txn::Durability::Sync, "the default");
    tx.set_durability(nexdb_txn::Durability::Async);
    tx.insert(t, row(1, "a")).unwrap();
    let ts = tx.commit().unwrap().unwrap();
    assert_eq!((e.visible_ts(), e.assigned_ts()), (ts, ts));
    assert!(e.durable_ts() < ts, "an Async commit alone is not synced");
    assert!(
        e.begin()
            .get_by_pk(t, &[Value::Int64(1)])
            .unwrap()
            .is_some()
    );
    // A crash now may lose it, never the table.
    let crashed = Engine::open(Arc::new(vfs.crash(3)), config()).unwrap();
    assert!(crashed.visible_ts() == created || crashed.visible_ts() == ts);
    drop(crashed);
    assert_eq!(e.sync(), Ok(ts));
    assert_eq!(e.durable_ts(), ts);
    assert_eq!(e.sync(), Ok(ts), "nothing more to sync");
    for seed in 0..10 {
        let recovered = Engine::open(Arc::new(vfs.crash(seed)), config()).unwrap();
        assert_eq!(
            recovered.visible_ts(),
            ts,
            "durable after sync, seed {seed}"
        );
    }
    // An Async commit, then a Sync one: both durable when the Sync one returns.
    let mut tx = e.begin();
    tx.set_durability(nexdb_txn::Durability::Async);
    tx.insert(t, row(2, "b")).unwrap();
    tx.commit().unwrap();
    let mut tx = e.begin();
    tx.insert(t, row(3, "c")).unwrap();
    let ts = tx.commit().unwrap().unwrap();
    assert_eq!(e.durable_ts(), ts);
    // DDL drains: an Async commit before it is durable once the DDL returns.
    let mut tx = e.begin();
    tx.set_durability(nexdb_txn::Durability::Async);
    tx.insert(t, row(4, "d")).unwrap();
    tx.commit().unwrap();
    let (_, ddl) = e.create_table(kv("u")).unwrap();
    assert_eq!(
        (e.durable_ts(), e.visible_ts(), e.assigned_ts()),
        (ddl, ddl, ddl)
    );
}

/// Phase 20 (ADR 0023 decisions 2.3 and 6): a failed sync poisons; the commit's outcome is
/// unknown (its record is in the WAL), `durable_ts` never rises again, `Engine::sync` and later
/// commits fail, and recovery opens.
#[test]
fn a_failed_sync_poisons_and_freezes_durable_ts() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    let mut tx = e.begin();
    tx.set_durability(nexdb_txn::Durability::Async);
    tx.insert(t, row(1, "a")).unwrap();
    let async_ts = tx.commit().unwrap().unwrap();
    let durable = e.durable_ts();
    vfs.fail_syncs(1.0);
    let mut tx = e.begin();
    tx.insert(t, row(2, "b")).unwrap();
    assert_eq!(tx.commit(), Err(Error::CommitOutcomeUnknown));
    assert!(e.poisoned());
    vfs.clear_faults();
    assert_eq!(e.durable_ts(), durable, "frozen");
    assert!(e.sync().is_err());
    let mut tx = e.begin();
    tx.insert(t, row(3, "c")).unwrap();
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert_eq!(e.durable_ts(), durable);
    drop(e);
    let recovered = Engine::open(Arc::new(vfs.crash(1)), config()).unwrap();
    assert!(recovered.visible_ts() >= durable);
    assert!(recovered.visible_ts() <= async_ts.next());
}

/// Offsets of the frames of a WAL format 3 segment (`len | crc | synced_through | payload`).
fn frame_offsets(data: &[u8]) -> Vec<usize> {
    let mut pos = nexdb_log::wal::HEADER_LEN;
    let mut out = Vec::new();
    while pos + 4 <= data.len() {
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        if len == 0 {
            break;
        }
        out.push(pos);
        pos += 16 + len;
    }
    out
}

/// Code review of Phase 20, finding 1d: bit rot in the final synced group of the last segment
/// (no later frame protects it) is not detected as corruption; recovery reports it as frames
/// lost after a tear in its open result (`RecoveryReport::lost_after_tear`, `torn_tail`). A
/// clean close seals the segment, after which the same damage is `WalCorrupted`.
#[test]
fn bit_rot_in_the_final_synced_group_is_reported_at_open() {
    let setup = || {
        let vfs = SimVfs::new(21);
        let e = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
        let (t, created) = e.create_table(kv("t")).unwrap();
        for k in 0..3 {
            let mut tx = e.begin();
            tx.set_durability(nexdb_txn::Durability::Async);
            tx.insert(t, row(k, "x")).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(e.sync(), Ok(Timestamp::new(created.get() + 3)));
        (vfs, e, created)
    };
    let damage = |vfs: &SimVfs| {
        let (_, name) = nexdb_log::wal::list_segments(vfs).unwrap()[0].clone();
        let mut data = nexdb_log::Vfs::open(vfs, &name)
            .unwrap()
            .read_all()
            .unwrap();
        let first_async = frame_offsets(&data)[1];
        data[first_async + 16 + 5] ^= 0x01;
        vfs.overwrite(&name, data);
    };
    // A crash right after the sync (the engine still open): the residual window.
    let (vfs, e, created) = setup();
    let crashed = vfs.crash(1);
    drop(e);
    damage(&crashed);
    let recovered = Engine::open(Arc::new(crashed), config()).unwrap();
    let report = recovered.recovery_report();
    assert_eq!(recovered.visible_ts(), created, "the synced group is lost");
    assert!(report.torn_tail);
    assert_eq!(report.lost_after_tear, 2, "and reported at open");
    // A clean close seals the segment: the same damage is corruption.
    let (vfs, e, _) = setup();
    drop(e);
    damage(&vfs);
    assert!(matches!(
        Engine::open(Arc::new(vfs), config()),
        Err(Error::WalCorrupted { .. })
    ));
}

/// Phase 20 item 4: preallocated WAL segments on real files (`StdVfs`, a background executor
/// preparing spares): commits roll over many segments, and the database reopens with all of
/// them, also after a clean close.
#[cfg(unix)]
#[test]
#[allow(clippy::disallowed_methods)] // the test owns its temporary directory
fn preallocated_segments_on_real_files() {
    let dir = std::env::temp_dir().join(format!("nexdb-prealloc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = || EngineConfig {
        executor: Some(nexdb_txn::ThreadExecutor::new()),
        wal_preallocation: nexdb_txn::WalPreallocation::Auto,
        ..config()
    };
    let vfs = Arc::new(nexdb_log::StdVfs::new(&dir).unwrap());
    let e = Engine::create(vfs.clone(), cfg()).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    let mut last = Timestamp::ZERO;
    for k in 0..300 {
        let mut tx = e.begin();
        tx.insert(t, row(k, &"p".repeat(50))).unwrap();
        last = tx.commit().unwrap().unwrap();
        if k % 50 == 0 {
            // Give the spare task a chance (the rollovers fall back to creating inline).
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    assert!(e.wal_spares_used().unwrap() > 0, "rollovers used spares");
    drop(e);
    let segments = nexdb_log::wal::list_segments(vfs.as_ref()).unwrap();
    assert!(segments.len() > 3, "{segments:?}");
    let e = Engine::open(vfs.clone(), cfg()).unwrap();
    assert_eq!(e.visible_ts(), last);
    assert_eq!(e.begin().scan(t).unwrap().len(), 300);
    drop(e);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Phase 20 item 4: a spare segment survives checkpoint cleanup (which deletes temporary
/// files) and becomes the next segment; preallocation forced on `SimVfs` without an executor
/// (`maintain_storage` prepares the spare).
#[test]
fn spare_segments_survive_checkpoints() {
    let vfs = SimVfs::new(31);
    let cfg = || EngineConfig {
        wal_preallocation: nexdb_txn::WalPreallocation::On,
        ..config()
    };
    let e = Engine::create(Arc::new(vfs.clone()), cfg()).unwrap();
    let (t, _) = e.create_table(kv("t")).unwrap();
    for k in 0..200 {
        if k % 20 == 0 {
            e.maintain_storage();
            e.checkpoint().unwrap();
        }
        let mut tx = e.begin();
        tx.insert(t, row(k, &"s".repeat(40))).unwrap();
        tx.commit().unwrap();
    }
    assert!(e.wal_spares_used().unwrap() > 0);
    let last = e.visible_ts();
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), cfg()).unwrap();
    assert_eq!(e.visible_ts(), last);
}

/// Phase 22 item 0: `wal_appended_bytes` grows by exactly the WAL frames a commit appends (the
/// `SimVfs` bytes under `wal-`), and a read-only transaction appends nothing.
#[test]
fn wal_appended_bytes_count_commit_frames() {
    let vfs = SimVfs::new(1);
    let (e, t) = engine(&vfs);
    let (bytes, files) = (e.wal_appended_bytes(), vfs.appended_bytes("wal-"));
    let mut tx = e.begin();
    tx.insert(t, row(1, "one")).unwrap();
    tx.commit().unwrap();
    let grown = e.wal_appended_bytes() - bytes;
    assert!(grown > 0);
    assert_eq!(grown, vfs.appended_bytes("wal-") - files);
    let before = e.wal_appended_bytes();
    drop(e.begin_read_only());
    assert_eq!(e.wal_appended_bytes(), before);
}
