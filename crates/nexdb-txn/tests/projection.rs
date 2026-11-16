//! Column projection tests (Phase 4 spec, exit criteria 2–3; work items 5–6).

#![allow(clippy::unwrap_used)]

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, ProjectionId, Row, TableDefInput, TableId, Timestamp,
    Value, ValueRange,
};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_txn::{Engine, EngineConfig, Lifecycle, TestHooks};

const T: TableId = TableId::ZERO;
const P: ProjectionId = ProjectionId::ZERO;
const WAIT: Duration = Duration::from_secs(1);

fn table() -> TableDefInput {
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Float64,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(id: i64, cat: &str, v: Option<f64>) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        v.map_or(Value::Null, Value::float),
    ])
}

fn engine(capacity: usize) -> Engine {
    let config = EngineConfig {
        durable: DurableConfig {
            segment_size: 1 << 16,
            phase_probe: None,
            ..DurableConfig::default()
        },
        stream_capacity: capacity,
        block_rows: 2,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    e.create_table(table()).unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(2)])
        .unwrap();
    e
}

fn insert(e: &Engine, rows: &[(i64, Option<f64>)]) -> Timestamp {
    let mut tx = e.begin();
    for (id, v) in rows {
        tx.insert(T, row(*id, "c", *v)).unwrap();
    }
    tx.commit().unwrap().unwrap()
}

fn update(e: &Engine, id: i64, v: Option<f64>) -> Timestamp {
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(id)]).unwrap().unwrap();
    tx.update(T, rid, row(id, "c", v)).unwrap();
    tx.commit().unwrap().unwrap()
}

fn delete(e: &Engine, id: i64) -> Timestamp {
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(id)]).unwrap().unwrap();
    tx.delete(T, rid).unwrap();
    tx.commit().unwrap().unwrap()
}

/// Column path equals row path at this snapshot (both through the same read view).
fn assert_same(e: &Engine, ts: Timestamp, filter: Option<&ValueRange>) {
    let view = e.read_at(ts).unwrap();
    assert_eq!(
        view.scan_projection(P, filter).unwrap(),
        view.scan_projected(P, filter).unwrap(),
        "at {ts}"
    );
}

fn range(lower: Bound<f64>, upper: Bound<f64>) -> ValueRange {
    ValueRange {
        column: ColumnId::new(2),
        lower: lower.map(Value::float),
        upper: upper.map(Value::float),
    }
}

#[test]
fn build_and_scan_with_overlay() {
    let e = engine(1_000);
    insert(
        &e,
        &[
            (1, Some(1.0)),
            (2, None),
            (3, Some(3.0)),
            (4, Some(f64::NAN)),
        ],
    );
    assert_eq!(e.projection_lifecycle(P), Some(Lifecycle::Registered));
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    let ts = e.visible_ts();
    assert_same(&e, ts, None);
    let gt2 = range(Bound::Excluded(2.0), Bound::Unbounded);
    assert_same(&e, ts, Some(&gt2));
    let batch = e.begin().scan_projection(P, Some(&gt2)).unwrap();
    let ids: Vec<_> = batch
        .rows()
        .into_iter()
        .map(|(_, v)| v[0].clone())
        .collect();
    assert_eq!(
        ids,
        vec![Value::Int64(3), Value::Int64(4)],
        "NULL never matches; NaN sorts above every number"
    );

    let mut tx = e.begin();
    let (r1, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
    tx.update(T, r1, row(1, "c", Some(9.0))).unwrap();
    tx.insert(T, row(5, "c", Some(5.0))).unwrap();
    assert_eq!(
        tx.scan_projection(P, Some(&gt2)).unwrap(),
        tx.scan_projected(P, Some(&gt2)).unwrap(),
        "own writes overlaid"
    );
    assert_eq!(tx.scan_projection(P, Some(&gt2)).unwrap().len(), 4);

    let not_projected = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    };
    assert!(matches!(
        tx.scan_projection(P, Some(&not_projected)),
        Err(Error::InvalidSchema { .. })
    ));
    let wrong_type = ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(1)),
        upper: Bound::Unbounded,
    };
    assert_eq!(
        tx.scan_projection(P, Some(&wrong_type)),
        Err(Error::TypeMismatch {
            column: ColumnId::new(2)
        })
    );
    assert_eq!(
        tx.scan_projection(ProjectionId::new(7), None),
        Err(Error::UnknownProjection {
            projection: ProjectionId::new(7)
        })
    );
}

/// Phase 11, exit criterion 1: once attached, every fresh snapshot is covered without any
/// maintenance step, and older pinned snapshots stay exact.
#[test]
fn fresh_snapshots_are_covered_without_maintenance() {
    let e = engine(1_000);
    insert(&e, &[(1, Some(1.0)), (2, Some(2.0))]);
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    assert_eq!(e.projection_lifecycle(P), Some(Lifecycle::Attached));
    let mut pins = vec![e.read_at(e.visible_ts()).unwrap()];
    for k in 0..20 {
        let ts = match k % 3 {
            0 => insert(&e, &[(10 + k, Some(k as f64))]),
            1 => update(&e, 1, Some(k as f64)),
            _ => delete(&e, 10 + k - 2),
        };
        assert_eq!(e.projection_coverage(P).unwrap().upper, ts);
        let fresh = e.begin_read_only();
        assert_eq!(fresh.snapshot().read_ts, ts);
        assert_eq!(
            fresh.scan_projection(P, None).unwrap(),
            fresh.scan_projected(P, None).unwrap()
        );
        pins.push(e.read_at(ts).unwrap());
    }
    for view in &pins {
        assert_eq!(
            view.scan_projection(P, None).unwrap(),
            view.scan_projected(P, None).unwrap()
        );
    }
}

/// A rebuild request empties the root; the task rebuilds the projection at a new `T0`, below
/// which snapshots are permanently not covered (the fallback still answers).
#[test]
fn a_rebuild_request_rebuilds() {
    let e = engine(1_000);
    insert(&e, &[(1, Some(1.0))]);
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    let old = e.read_at(e.visible_ts()).unwrap();
    e.rebuild_projection(P);
    assert_eq!(e.projection_lifecycle(P), Some(Lifecycle::Registered));
    assert!(matches!(
        old.scan_projection(P, None),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    for k in 2..8 {
        insert(&e, &[(k, Some(k as f64))]);
    }
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    assert!(
        !e.wait_for_coverage(P, old.snapshot().read_ts, WAIT),
        "below the rebuilt T0: permanent"
    );
    assert!(matches!(
        old.scan_projection(P, None),
        Err(Error::NotCovered { .. })
    ));
    assert_eq!(
        old.scan_projected(P, None).unwrap().len(),
        1,
        "the fallback still answers"
    );
    assert_same(&e, e.visible_ts(), None);
}

/// A compaction swaps at `T' = max(version horizon, T0)`: a live pin is never uncovered; once
/// the pin is gone, the next compaction raises the lower bound to the new horizon.
#[test]
fn compaction_never_uncovers_a_live_snapshot() {
    let e = engine(1_000);
    insert(&e, &[(1, Some(1.0)), (2, Some(2.0)), (3, Some(3.0))]);
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    let t0 = e.projection_coverage(P).unwrap().lower;
    let before = e.read_at(e.visible_ts()).unwrap();
    update(&e, 1, Some(10.0));
    delete(&e, 2);
    e.compact(P);
    e.maintain();
    assert_eq!(e.projection_stats().compactions.load(Ordering::Relaxed), 1);
    let coverage = e.projection_coverage(P).unwrap();
    assert_eq!(
        coverage.lower,
        before.snapshot().read_ts.max(t0),
        "T' is the horizon held by the pin"
    );
    assert_eq!(coverage.upper, e.visible_ts());
    assert_same(&e, before.snapshot().read_ts, None);
    let between = e.read_at(e.visible_ts()).unwrap();
    insert(&e, &[(4, Some(4.0))]);
    update(&e, 3, None);
    drop(before);
    e.compact(P);
    e.maintain();
    assert_eq!(e.projection_stats().compactions.load(Ordering::Relaxed), 2);
    let coverage = e.projection_coverage(P).unwrap();
    assert_eq!(
        coverage.lower,
        between.snapshot().read_ts,
        "held by the second pin"
    );
    assert_same(&e, between.snapshot().read_ts, None);
    drop(between);
    e.compact(P);
    e.maintain();
    assert_eq!(e.projection_coverage(P).unwrap().lower, e.visible_ts());
    assert!(
        e.projection_stats()
            .post_compaction_scans
            .load(Ordering::Relaxed)
            == 0
    );
    insert(&e, &[(5, None)]);
    assert_same(&e, e.visible_ts(), None);
    assert_same(
        &e,
        e.visible_ts(),
        Some(&range(Bound::Included(2.0), Bound::Unbounded)),
    );
    assert!(
        e.projection_stats()
            .post_compaction_scans
            .load(Ordering::Relaxed)
            > 0
    );
}

/// GC rewrites the delta once at least `max(N, len / 2)` entries are reclaimable at the
/// horizon: the lower bound rises to the horizon, never above a live pin.
#[test]
fn gc_rewrites_the_delta_and_raises_coverage() {
    let config = EngineConfig {
        block_rows: 2,
        test: TestHooks {
            work_batch: 2,
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    e.create_table(table()).unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(2)])
        .unwrap();
    insert(&e, &[(1, Some(1.0)), (2, Some(2.0))]);
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    let t0 = e.projection_coverage(P).unwrap().lower;
    let pin = e.read_at(e.visible_ts()).unwrap();
    for v in 0..5 {
        update(&e, 1, Some(f64::from(v)));
    }
    delete(&e, 2);
    assert_eq!(e.projection_delta_len(P), Some(6));
    e.gc();
    assert_eq!(
        e.projection_stats().rewrites.load(Ordering::Relaxed),
        0,
        "pinned"
    );
    assert_eq!(e.projection_coverage(P).unwrap().lower, t0);
    assert_same(&e, pin.snapshot().read_ts, None);
    drop(pin);
    let h = e.gc().horizon;
    assert_eq!(e.projection_stats().rewrites.load(Ordering::Relaxed), 1);
    assert_eq!(
        e.projection_delta_len(P),
        Some(2),
        "newest per row at the horizon"
    );
    let coverage = e.projection_coverage(P).unwrap();
    assert_eq!(coverage.lower, h, "lower bound is max(T0, horizon)");
    assert_same(&e, e.visible_ts(), None);
    e.gc();
    assert_eq!(
        e.projection_stats().rewrites.load(Ordering::Relaxed),
        1,
        "nothing more to reclaim"
    );
}

#[test]
fn projections_survive_recovery_as_definitions() {
    let vfs = SimVfs::new(3);
    let config = EngineConfig {
        block_rows: 2,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    e.create_table(table()).unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(2)])
        .unwrap();
    insert(&e, &[(1, Some(1.0)), (2, None)]);
    e.checkpoint().unwrap(); // the projection DDL is recovered from the checkpoint
    insert(&e, &[(3, Some(3.0))]);
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), config).unwrap();
    assert_eq!(e.projection_lifecycle(P), Some(Lifecycle::Registered));
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    assert_same(&e, e.visible_ts(), None);
    assert_eq!(e.begin().scan_projection(P, None).unwrap().len(), 3);
}

#[test]
fn commits_to_other_tables_advance_coverage() {
    let e = engine(1_000);
    let mut other = table();
    other.name = "u".to_owned();
    let (u, _) = e.create_table(other).unwrap();
    insert(&e, &[(1, Some(1.0))]);
    let mut tx = e.begin();
    tx.insert(u, row(1, "c", None)).unwrap();
    let ts = tx.commit().unwrap().unwrap();
    assert!(e.wait_for_coverage(P, ts, WAIT));
    assert_eq!(e.projection_coverage(P).unwrap().upper, e.visible_ts());
    assert_eq!(e.projection_lifecycle(P), Some(Lifecycle::Attached));
}

#[test]
fn a_future_snapshot_is_not_covered() {
    let e = engine(1_000);
    insert(&e, &[(1, Some(1.0))]);
    assert!(!e.wait_for_coverage(P, e.visible_ts().next(), WAIT));
}

/// One executor serves engines one after another (Phase 4 code review: dropping the first
/// engine stopped the executor for good).
#[test]
fn an_executor_survives_reopening() {
    let vfs = SimVfs::new(5);
    let executor = nexdb_txn::ThreadExecutor::new();
    let config = EngineConfig {
        executor: Some(executor.clone()),
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    e.create_table(table()).unwrap();
    e.create_projection("p", T, vec![ColumnId::ZERO]).unwrap();
    insert(&e, &[(1, Some(1.0))]);
    assert!(e.wait_for_coverage(P, e.visible_ts(), Duration::from_secs(5)));
    drop(e);
    let e = Engine::open(Arc::new(vfs.crash(1)), config).unwrap();
    assert!(
        e.wait_for_coverage(P, e.visible_ts(), Duration::from_secs(5)),
        "the reopened engine is maintained"
    );
    drop(e);
    assert!(executor.panics().is_empty());
}

/// Phase 4, exit criterion 2 as a property, with random maintenance, compactions and GC: at
/// every pinned snapshot the column path either answers exactly the row path or reports
/// `NotCovered`, never a stale result; once attached, a snapshot at or above the lower bound
/// is always answered (Phase 11).
#[test]
fn partial_pumps_are_never_stale() {
    use rand::{Rng, SeedableRng};
    let (mut answered, mut not_covered) = (0, 0);
    for seed in 0..100 {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
        let config = EngineConfig {
            block_rows: 2,
            test: TestHooks {
                work_batch: 2,
                ..TestHooks::default()
            },
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(seed)), config).unwrap();
        e.create_table(table()).unwrap();
        e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(2)])
            .unwrap();
        let mut pins = Vec::new();
        for _ in 0..60 {
            match rng.random_range(0..8) {
                0..=3 => {
                    let id = rng.random_range(0..8);
                    let v = Some(f64::from(rng.random_range(0..10)));
                    let mut tx = e.begin();
                    match tx.get_by_pk(T, &[Value::Int64(id)]).unwrap() {
                        Some((rid, _)) if rng.random_bool(0.3) => tx.delete(T, rid).unwrap(),
                        Some((rid, _)) => tx.update(T, rid, row(id, "c", v)).unwrap(),
                        None => {
                            tx.insert(T, row(id, "c", v)).unwrap();
                        }
                    }
                    tx.commit().unwrap();
                }
                4 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                5 if !pins.is_empty() => {
                    pins.swap_remove(rng.random_range(0..pins.len()));
                }
                6 => {
                    e.gc();
                }
                _ => {
                    e.maintain();
                }
            }
            if rng.random_bool(0.2) {
                e.compact(P);
            }
            let filter = range(Bound::Excluded(4.0), Bound::Unbounded);
            for view in &pins {
                for f in [None, Some(&filter)] {
                    match view.scan_projection(P, f) {
                        Ok(batch) => {
                            assert_eq!(batch, view.scan_projected(P, f).unwrap());
                            answered += 1;
                        }
                        Err(Error::NotCovered { .. }) => {
                            if let Some(c) = e.projection_coverage(P) {
                                assert!(view.snapshot().read_ts < c.lower, "attached");
                            }
                            not_covered += 1;
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
        }
    }
    eprintln!("answered {answered}, not covered {not_covered}");
    assert!(
        answered > 1_000 && not_covered > 100,
        "{answered} / {not_covered}"
    );
}

/// `scan_projection_columns` (Phase 7b spec): a subset in the requested order, a text column
/// as dictionary codes with strings added by the delta and by own writes, equal to the row
/// store; columns outside the projection are rejected; no columns gives row ids only.
#[test]
fn scan_projection_columns_subsets() {
    let e = engine(1_000);
    e.create_projection(
        "p2",
        T,
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
    )
    .unwrap();
    let p2 = ProjectionId::new(1);
    insert(&e, &[(1, Some(1.0)), (2, None), (3, Some(3.0))]);
    assert!(e.wait_for_coverage(p2, e.visible_ts(), WAIT));
    let mut tx = e.begin();
    tx.insert(T, row(4, "new", Some(4.0))).unwrap();
    tx.commit().unwrap();
    assert!(e.wait_for_coverage(p2, e.visible_ts(), WAIT));
    let mut tx = e.begin();
    tx.insert(T, row(5, "own", None)).unwrap();
    let (r1, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
    tx.update(T, r1, row(1, "new", Some(1.5))).unwrap();
    let (r3, _) = tx.get_by_pk(T, &[Value::Int64(3)]).unwrap().unwrap();
    tx.delete(T, r3).unwrap();
    let wanted = [ColumnId::new(2), ColumnId::new(1)];
    let subset = tx.scan_projection_columns(p2, &wanted, None).unwrap();
    let full = tx.scan_projected(p2, None).unwrap();
    assert_eq!(subset.row_ids, full.row_ids);
    assert_eq!(
        subset.columns,
        vec![full.columns[2].clone(), full.columns[1].clone()]
    );
    let cats: Vec<Value> = (0..subset.len())
        .map(|i| subset.columns[1].get(i))
        .collect();
    assert_eq!(
        cats,
        ["new", "c", "new", "own"].map(Value::text).to_vec(),
        "rows 1, 2, 4, 5"
    );
    let gt1 = range(Bound::Excluded(1.0), Bound::Unbounded);
    let filtered = tx
        .scan_projection_columns(p2, &[ColumnId::ZERO], Some(&gt1))
        .unwrap();
    assert_eq!(
        filtered
            .rows()
            .into_iter()
            .map(|(_, v)| v[0].clone())
            .collect::<Vec<_>>(),
        vec![Value::Int64(1), Value::Int64(4)]
    );
    let twice = tx
        .scan_projection_columns(p2, &[ColumnId::new(1), ColumnId::new(1)], None)
        .unwrap();
    assert_eq!(
        twice.columns,
        vec![full.columns[1].clone(), full.columns[1].clone()]
    );
    let none = tx.scan_projection_columns(p2, &[], None).unwrap();
    assert!(none.columns.is_empty());
    assert_eq!(none.row_ids, full.row_ids);
    assert!(matches!(
        tx.scan_projection_columns(P, &[ColumnId::new(1)], None),
        Err(Error::InvalidSchema { .. })
    ));
}

/// Phase 22 item 5a (ADR 0026 decision 6): projections reject `Decimal`, `Date` and
/// `Timestamp` columns with `InvalidSchema`; a projection of the table's P0 columns is
/// accepted.
#[test]
fn projections_reject_the_new_types() {
    let e = Engine::create(Arc::new(SimVfs::new(7)), EngineConfig::default()).unwrap();
    let mut def = table();
    for (name, t) in [
        ("price", DataType::decimal(12, 2).unwrap()),
        ("day", DataType::Date),
        ("at", DataType::Timestamp),
    ] {
        def.columns.push(ColumnDef {
            name: name.to_owned(),
            data_type: t,
            nullable: true,
        });
    }
    e.create_table(def).unwrap();
    for c in 3..6 {
        match e.create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(c)]) {
            Err(Error::InvalidSchema { message }) => {
                assert!(message.contains("projection"), "{message}");
            }
            other => panic!("column {c}: {other:?}"),
        }
    }
    let (p, _) = e
        .create_projection("p", T, vec![ColumnId::ZERO, ColumnId::new(2)])
        .unwrap();
    let mut tx = e.begin();
    tx.insert(
        T,
        Row::new(vec![
            Value::Int64(1),
            Value::text("a"),
            Value::float(0.5),
            Value::decimal(1_250, 2).unwrap(),
            Value::date_days(3).unwrap(),
            Value::Null,
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    let rows = e.begin_read_only().scan_projected(p, None).unwrap().rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, vec![Value::Int64(1), Value::float(0.5)]);
}
