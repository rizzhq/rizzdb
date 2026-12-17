//! Bitmap index tests.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId,
    Timestamp, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig};

const T: TableId = TableId::ZERO;
const I: IndexId = IndexId::ZERO;
const CAT: ColumnId = ColumnId::new(1);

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

fn row(id: i64, cat: &str) -> Row {
    Row::new(vec![Value::Int64(id), Value::text(cat), Value::Null])
}

fn insert(e: &Engine, rows: &[(i64, &str)]) -> Timestamp {
    let mut tx = e.begin();
    for (id, cat) in rows {
        tx.insert(T, row(*id, cat)).unwrap();
    }
    tx.commit().unwrap().unwrap()
}

#[test]
fn index_ddl_is_validated() {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert!(matches!(
        e.create_index("i", T, CAT),
        Err(Error::UnknownTable { .. })
    ));
    e.create_table(table()).unwrap();
    for (name, column, needle) in [
        ("", CAT, "empty"),
        ("i", ColumnId::new(2), "NOT NULL"),
        ("i", ColumnId::new(9), "out of range"),
    ] {
        match e.create_index(name, T, column) {
            Err(Error::InvalidSchema { message }) => assert!(message.contains(needle), "{message}"),
            other => panic!("{other:?}"),
        }
    }
    let (id, _) = e.create_index("i", T, CAT).unwrap();
    assert_eq!(id, I);
    assert!(matches!(
        e.create_index("i", T, ColumnId::ZERO),
        Err(Error::TableExists { .. })
    ));
    assert_eq!(
        e.create_index("j", T, ColumnId::ZERO).unwrap().0,
        IndexId::new(1)
    );
}

/// A bitmap index of several positions or
/// with a banded position is logged (the WAL grows, `visible_ts` moves) and survives a crash
/// reopen; an invalid definition is still `InvalidSchema` with nothing appended; `DROP COLUMN`
/// of any position's column is `ColumnInUse`.
#[test]
fn multi_column_and_banded_bitmap_indexes_are_logged() {
    use rizzdb_core::{Bands, BitmapColumn};
    let vfs = SimVfs::new(3);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(table()).unwrap();
    insert(&e, &[(1, "a")]);
    let banded = BitmapColumn {
        column: ColumnId::ZERO,
        bands: Some(Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap()),
    };
    // The definition's checks: a repeated column, a banded Text column, no column.
    let (wal, visible) = (e.wal_appended_bytes(), e.visible_ts());
    let repeated = [BitmapColumn::plain(CAT), BitmapColumn::plain(CAT)];
    let text = [BitmapColumn {
        column: CAT,
        bands: Some(Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap()),
    }];
    for columns in [&repeated[..], &text[..], &[]] {
        assert!(
            matches!(
                e.create_bitmap_index("m", T, columns),
                Err(Error::InvalidSchema { .. })
            ),
            "{columns:?}"
        );
        assert_eq!((e.wal_appended_bytes(), e.visible_ts()), (wal, visible));
    }
    let created = [
        (
            "two",
            vec![
                BitmapColumn::plain(ColumnId::ZERO),
                BitmapColumn::plain(CAT),
            ],
        ),
        ("banded", vec![banded.clone()]),
        ("both", vec![BitmapColumn::plain(CAT), banded]),
    ];
    let mut ids = Vec::new();
    for (name, columns) in &created {
        let wal = e.wal_appended_bytes();
        let (i, ts) = e.create_bitmap_index(name, T, columns).unwrap();
        assert!(e.wal_appended_bytes() > wal, "{name}: logged");
        assert_eq!(e.visible_ts(), ts);
        ids.push(i);
    }
    // Any position's column is in use, the second one included.
    assert!(matches!(
        e.drop_column(T, CAT),
        Err(Error::ColumnInUse { .. })
    ));
    drop(e);
    let e = Engine::open(
        Arc::new(vfs.crash(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let tx = e.begin();
    for ((name, _), i) in created.iter().zip(&ids) {
        assert_eq!(tx.index(name), Some(*i), "{name}");
    }
}

#[test]
fn index_ddl_counts_in_catalog_versions_and_survives_recovery() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(table()).unwrap();
    let before = e.begin();
    insert(&e, &[(1, "a")]);
    e.create_index("i", T, CAT).unwrap();
    // A second table's DDL advances the catalog version.
    e.create_table(TableDefInput {
        name: "u".to_owned(),
        ..table()
    })
    .unwrap();
    let tx = e.begin();
    assert_eq!(tx.snapshot().catalog_version, CatalogVersion::new(3));
    assert_eq!(tx.index("i"), Some(I));
    assert_eq!(before.index("i"), None);
    drop((before, tx));
    // A write after the DDL carries the new catalog version; the durable layer validates it.
    insert(&e, &[(2, "b")]);
    e.checkpoint().unwrap();
    e.create_index("j", T, ColumnId::ZERO).unwrap();
    insert(&e, &[(3, "c")]);
    drop(e);
    let e = Engine::open(
        Arc::new(vfs.crash(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let tx = e.begin();
    assert_eq!(tx.snapshot().catalog_version, CatalogVersion::new(4));
    assert_eq!(tx.index("i"), Some(I));
    assert_eq!(tx.index("j"), Some(IndexId::new(1)));
    drop(tx);
    insert(&e, &[(4, "d")]);
    assert_eq!(e.create_index("k", T, CAT).unwrap().0, IndexId::new(2));
}

fn engine(capacity: usize) -> Engine {
    let config = EngineConfig {
        stream_capacity: capacity,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    e.create_table(table()).unwrap();
    e.create_index("i", T, CAT).unwrap();
    e
}

fn set_cat(e: &Engine, id: i64, cat: &str) -> Timestamp {
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(id)]).unwrap().unwrap();
    tx.update(T, rid, row(id, cat)).unwrap();
    tx.commit().unwrap().unwrap()
}

fn delete(e: &Engine, id: i64) -> Timestamp {
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(id)]).unwrap().unwrap();
    tx.delete(T, rid).unwrap();
    tx.commit().unwrap().unwrap()
}

/// Index path equals scan path at this snapshot, for every category and the facets.
fn assert_same(e: &Engine, ts: Timestamp) {
    let view = e.read_at(ts).unwrap();
    for cat in ["a", "b", "c", "x"] {
        let v = Value::text(cat);
        assert_eq!(
            view.index_lookup(I, &v).unwrap(),
            view.lookup_by_scan(I, &v).unwrap(),
            "{cat} at {ts}"
        );
        assert_eq!(
            view.index_scan(I, &v, &COLUMNS).unwrap().rows(),
            projected(view.lookup_by_scan(I, &v).unwrap()),
            "index_scan {cat} at {ts}"
        );
    }
    assert_eq!(
        view.facet_counts(I).unwrap(),
        view.facets_by_scan(I).unwrap()
    );
}

fn stat(
    e: &Engine,
    f: impl Fn(&rizzdb_txn::IndexStats) -> &std::sync::atomic::AtomicUsize,
) -> usize {
    f(e.index_stats()).load(std::sync::atomic::Ordering::Relaxed)
}

const WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The columns `index_scan` is asked for (out of table order, one twice).
const COLUMNS: [ColumnId; 4] = [ColumnId::new(2), ColumnId::ZERO, CAT, ColumnId::ZERO];

fn projected(rows: Vec<(rizzdb_core::RowId, Row)>) -> Vec<(rizzdb_core::RowId, Vec<Value>)> {
    rows.into_iter()
        .map(|(id, r)| {
            (
                id,
                COLUMNS
                    .iter()
                    .map(|c| r.values()[c.index()].clone())
                    .collect(),
            )
        })
        .collect()
}

/// `index_scan`: exact rows from the index, values from the table's store,
/// own writes merged by `RowId`.
#[test]
fn index_scan_fetches_from_the_store() {
    let e = engine(1_000);
    insert(&e, &[(1, "a"), (2, "a"), (3, "b"), (4, "a"), (5, "c")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    let check = |tx: &rizzdb_txn::Txn<'_>| {
        for cat in ["a", "b", "c", "x"] {
            let v = Value::text(cat);
            assert_eq!(
                tx.index_scan(I, &v, &COLUMNS).unwrap().rows(),
                projected(tx.lookup_by_scan(I, &v).unwrap()),
                "{cat}"
            );
            let ids = tx.index_scan(I, &v, &[]).unwrap();
            assert!(ids.columns.is_empty());
            assert_eq!(ids.len(), tx.lookup_by_scan(I, &v).unwrap().len());
        }
    };
    check(&e.begin());
    assert!(stat(&e, |s| &s.store_fetches) > 0, "from the store");
    set_cat(&e, 1, "b"); // dirty
    insert(&e, &[(6, "a")]);
    delete(&e, 4);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    let mut tx = e.begin();
    check(&tx);
    assert!(stat(&e, |s| &s.rechecked) > 0, "dirty rows were rechecked");
    let (r2, _) = tx.get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
    tx.update(T, r2, row(2, "c")).unwrap();
    tx.insert(T, row(7, "a")).unwrap();
    let (r6, _) = tx.get_by_pk(T, &[Value::Int64(6)]).unwrap().unwrap();
    tx.delete(T, r6).unwrap();
    check(&tx);
}

#[test]
fn lookup_and_facets_with_recheck_and_overlay() {
    let e = engine(1_000);
    insert(&e, &[(1, "a"), (2, "a"), (3, "b"), (4, "c")]);
    assert_eq!(
        e.index_lifecycle(I),
        Some(rizzdb_txn::SyncLifecycle::Registered)
    );
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    set_cat(&e, 1, "b"); // stale bit 1 under "a"
    delete(&e, 4); // stale bit 4 under "c"
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    let ts = e.visible_ts();
    assert_same(&e, ts);
    let tx = e.begin();
    assert_eq!(
        tx.facet_counts(I).unwrap(),
        vec![(Value::text("a"), 1), (Value::text("b"), 2)],
        "zeros dropped; counts after recheck"
    );
    assert!(stat(&e, |s| &s.false_positives) >= 2);
    drop(tx);

    let mut tx = e.begin();
    let (r2, _) = tx.get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
    tx.update(T, r2, row(2, "b")).unwrap(); // own update a → b
    tx.insert(T, row(5, "x")).unwrap(); // own insert, value no committed row has
    let (r3, _) = tx.get_by_pk(T, &[Value::Int64(3)]).unwrap().unwrap();
    tx.delete(T, r3).unwrap(); // own delete
    assert_eq!(tx.facet_counts(I).unwrap(), tx.facets_by_scan(I).unwrap());
    assert_eq!(
        tx.facet_counts(I).unwrap(),
        vec![(Value::text("b"), 2), (Value::text("x"), 1)]
    );
    for cat in ["a", "b", "x"] {
        let v = Value::text(cat);
        assert_eq!(
            tx.index_lookup(I, &v).unwrap(),
            tx.lookup_by_scan(I, &v).unwrap()
        );
    }
    // Error order: unknown index, then type (Null is a mismatch), then coverage.
    assert_eq!(
        tx.index_lookup(IndexId::new(9), &Value::Null),
        Err(Error::UnknownIndex {
            index: IndexId::new(9)
        })
    );
    for v in [Value::Null, Value::Int64(1)] {
        assert_eq!(
            tx.index_lookup(I, &v),
            Err(Error::TypeMismatch { column: CAT })
        );
        assert_eq!(
            tx.lookup_by_scan(I, &v),
            Err(Error::TypeMismatch { column: CAT })
        );
    }
}

/// Before its first attach an index answers `NotCovered` at once (coverage `None`) and the scan
/// path answers; once attached it is synchronous: every fresh snapshot is covered without
/// waiting.
#[test]
fn an_unattached_index_is_not_covered_and_an_attached_one_covers_fresh_snapshots() {
    let e = engine(1_000);
    insert(&e, &[(1, "a")]);
    let tx = e.begin();
    assert!(matches!(
        tx.index_lookup(I, &Value::text("a")),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    assert_eq!(tx.lookup_by_scan(I, &Value::text("a")).unwrap().len(), 1);
    drop(tx);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    assert_eq!(
        e.index_lifecycle(I),
        Some(rizzdb_txn::SyncLifecycle::Attached)
    );
    for k in 2..20 {
        let ts = insert(&e, &[(k, if k % 2 == 0 { "a" } else { "b" })]);
        assert_eq!(
            e.index_coverage(I).unwrap().upper,
            ts,
            "no maintenance step"
        );
        assert_same(&e, ts);
    }
}

/// A rebuild request retires the writer: the index is `Registered` with an empty root until
/// its task rebuilds it through the handover (whose subscription ends at the attach).
#[test]
fn rebuild_retires_the_writer_and_rebuilds() {
    let e = engine(1_000);
    insert(&e, &[(1, "a"), (2, "b")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    assert_eq!(e.subscription_count(), 0, "attached: no subscription");
    let old = e.read_at(e.visible_ts()).unwrap();
    e.rebuild_index(I);
    assert_eq!(
        e.index_lifecycle(I),
        Some(rizzdb_txn::SyncLifecycle::Registered)
    );
    assert!(matches!(
        old.index_lookup(I, &Value::text("a")),
        Err(Error::NotCovered { coverage: None, .. })
    ));
    insert(&e, &[(3, "a")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    assert_eq!(e.subscription_count(), 0);
    assert!(
        !e.wait_for_index(I, old.snapshot().read_ts, WAIT),
        "below the rebuilt Tb: permanent"
    );
    assert!(matches!(
        old.index_lookup(I, &Value::text("a")),
        Err(Error::NotCovered { .. })
    ));
    assert_same(&e, e.visible_ts());
    assert_eq!(stat(&e, |s| &s.rebuilds), 1);
    assert_eq!(stat(&e, |s| &s.resets), 1);
    assert_eq!(stat(&e, |s| &s.builds), 2);
}

/// An attached index is applied in the commit section: a full commit-stream queue (capacity 2)
/// does not disconnect it.
#[test]
fn a_full_stream_does_not_disconnect_an_attached_index() {
    let e = engine(2);
    insert(&e, &[(1, "a")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    for k in 2..6 {
        insert(&e, &[(k, "b")]);
    }
    e.maintain();
    assert_eq!(stat(&e, |s| &s.resets), 0);
    assert_eq!(
        e.index_lifecycle(I),
        Some(rizzdb_txn::SyncLifecycle::Attached)
    );
    assert_same(&e, e.visible_ts());
}

#[test]
fn gc_prunes_bits_but_keeps_those_a_retained_version_needs() {
    let e = engine(1_000);
    insert(&e, &[(1, "a"), (2, "a"), (3, "b")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    let pin = e.read_at(e.visible_ts()).unwrap();
    set_cat(&e, 1, "b");
    delete(&e, 3);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    e.gc();
    assert_eq!(
        stat(&e, |s| &s.bits_pruned),
        0,
        "the pin still sees 1 = a and 3 = b"
    );
    // Rows 1 and 3 changed after the horizon: the per-row prune leaves them for a later pass,
    // so nothing is counted as kept for an older version yet.
    assert_eq!(stat(&e, |s| &s.bits_kept_for_older), 0);
    assert_same(&e, pin.snapshot().read_ts);
    drop(pin);
    e.gc();
    assert_eq!(stat(&e, |s| &s.bits_pruned), 2, "1 under a, 3 under b");
    assert_same(&e, e.visible_ts());
    assert_eq!(e.index_coverage(I).unwrap().lower, e.horizon());
}

/// Sets a prune hook that, the first time it runs, updates row `key` to `cat` (between the
/// batch selection and the keep-set capture); returns whether it fired.
fn change_in_first_prune_step(
    e: &Engine,
    key: i64,
    cat: &'static str,
) -> Arc<std::sync::atomic::AtomicBool> {
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fired.clone();
    e.set_index_prune_hook(
        I,
        Some(Box::new(move |e, _| {
            if !f.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let mut tx = e.begin();
                let (rid, _) = tx.get_by_pk(T, &[Value::Int64(key)]).unwrap().unwrap();
                tx.update(T, rid, row(key, cat)).unwrap();
                tx.commit().unwrap();
            }
        })),
    );
    fired
}

/// Review of items 6b–10, finding 7, under synchronous apply: a dirty row selected for a prune
/// batch (last touched at or below the horizon) that a commit changes before its keep-set is
/// captured keeps its bit for the version visible at the horizon although that value is not
/// its latest ("kept for an older retained version"); its newer bits stay and it stays dirty.
#[test]
fn a_row_changed_after_its_batch_keeps_the_bit_of_the_version_at_the_horizon() {
    let e = engine(1_000);
    insert(&e, &[(1, "a"), (2, "a")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT)); // built: exact bits
    set_cat(&e, 1, "c"); // row 1 dirty: a and c
    let pin = e.read_at(e.visible_ts()).unwrap(); // the horizon: 1 = c
    let fired = change_in_first_prune_step(&e, 1, "b"); // after the horizon
    e.gc();
    assert!(fired.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(
        stat(&e, |s| &s.bits_pruned),
        1,
        "1 under a: no retained version has it"
    );
    assert_eq!(
        stat(&e, |s| &s.bits_kept_for_older),
        1,
        "1 under c: the version visible at the horizon"
    );
    assert_eq!(stat(&e, |s| &s.prune_rounds_kept_for_older), 1);
    assert_same(&e, pin.snapshot().read_ts);
    assert_same(&e, e.visible_ts());
    drop(pin);
    e.set_index_prune_hook(I, None);
    e.gc();
    assert_eq!(stat(&e, |s| &s.bits_pruned), 2, "then 1 under c");
    assert_same(&e, e.visible_ts());
}

/// A row whose versions `a`, `b` are at or below `H1` and
/// `c` above it is pruned at `H1` (bits `x` and `a` removed; `b` and `c` kept, and their codes
/// stay in the row's value set), then GC at `H2 ≥ ts(c)` removes `b` and settles the row;
/// superset and exactness after each pass. `c` is committed between the batch selection and
/// the keep-set capture of the first pass, so the row is in the `H1` batch. Fails if the
/// first install drops the kept codes (`b` would stay set on a clean row).
#[test]
fn a_row_unsettled_across_two_passes_is_settled_by_the_second() {
    let e = engine(1_000);
    insert(&e, &[(1, "x"), (2, "x")]);
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    set_cat(&e, 1, "a");
    set_cat(&e, 1, "b");
    let h1 = e.read_at(e.visible_ts()).unwrap(); // 1 = b at H1
    let fired = change_in_first_prune_step(&e, 1, "c");
    e.gc();
    assert!(fired.load(std::sync::atomic::Ordering::Relaxed));
    e.set_index_prune_hook(I, None);
    assert_eq!(
        stat(&e, |s| &s.bits_pruned),
        2,
        "x and a: no retained version at H1 has them"
    );
    assert_same(&e, h1.snapshot().read_ts);
    assert_same(&e, e.visible_ts());
    drop(h1);
    e.gc(); // H2 = visible: b goes, the row settles
    assert_eq!(stat(&e, |s| &s.bits_pruned), 3, "then b");
    let before = stat(&e, |s| &s.rechecked);
    assert_eq!(
        e.begin().facet_counts(I).unwrap(),
        vec![(Value::text("c"), 1), (Value::text("x"), 1)]
    );
    assert_eq!(
        stat(&e, |s| &s.rechecked),
        before,
        "the row left D: its count needs no recheck"
    );
    assert_same(&e, e.visible_ts());
}

#[test]
fn indexes_survive_recovery_as_definitions() {
    let vfs = SimVfs::new(3);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(table()).unwrap();
    e.create_index("i", T, CAT).unwrap();
    insert(&e, &[(1, "a"), (2, "b")]);
    drop(e);
    let e = Engine::open(
        Arc::new(vfs.crash(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        e.index_lifecycle(I),
        Some(rizzdb_txn::SyncLifecycle::Registered)
    );
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    assert_same(&e, e.visible_ts());
}

/// Bitmap indexes on a `Date` and a `Decimal` column (ADR-0026 decision 6).
/// Lookups and facets equal the scan path after inserts, updates moving rows between values
/// and a delete, and again after a checkpoint (persisted index files carry the data type,
/// a decimal's precision and scale included) and a reopen; a nullable new-type column is
/// refused as for any type.
#[test]
fn indexes_on_date_and_decimal_columns() {
    let price = DataType::decimal(9, 2).unwrap();
    let def = TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "day".to_owned(),
                data_type: DataType::Date,
                nullable: false,
            },
            ColumnDef {
                name: "price".to_owned(),
                data_type: price,
                nullable: false,
            },
            ColumnDef {
                name: "at".to_owned(),
                data_type: DataType::Timestamp,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    };
    let day = |d: i32| Value::date_days(d).unwrap();
    let cents = |c: i64| Value::decimal(i128::from(c), 2).unwrap();
    let row =
        |id: i64, d: i32, c: i64| Row::new(vec![Value::Int64(id), day(d), cents(c), Value::Null]);
    let vfs = SimVfs::new(9);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(def).unwrap();
    match e.create_index("at", T, ColumnId::new(3)) {
        Err(Error::InvalidSchema { message }) => assert!(message.contains("NOT NULL"), "{message}"),
        other => panic!("{other:?}"),
    }
    let (by_day, _) = e.create_index("day", T, ColumnId::new(1)).unwrap();
    let (by_price, _) = e.create_index("price", T, ColumnId::new(2)).unwrap();
    let mut tx = e.begin();
    for id in 0..40 {
        tx.insert(
            T,
            row(id, i32::try_from(id % 4).unwrap() - 2, (id % 3) * 1_250),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let mut tx = e.begin();
    for id in [3, 7] {
        let (rid, _) = tx.get_by_pk(T, &[Value::Int64(id)]).unwrap().unwrap();
        tx.update(T, rid, row(id, 40_000, -99_999)).unwrap();
    }
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(4)]).unwrap().unwrap();
    tx.delete(T, rid).unwrap();
    tx.commit().unwrap();
    let same = |e: &Engine| {
        for i in [by_day, by_price] {
            assert!(e.wait_for_index(i, e.visible_ts(), WAIT));
        }
        let view = e.begin_read_only();
        for (i, values) in [
            (
                by_day,
                vec![day(-2), day(-1), day(0), day(1), day(40_000), day(7)],
            ),
            (
                by_price,
                vec![
                    cents(0),
                    cents(1_250),
                    cents(2_500),
                    cents(-99_999),
                    cents(1),
                ],
            ),
        ] {
            for v in &values {
                assert_eq!(
                    view.index_lookup(i, v).unwrap(),
                    view.lookup_by_scan(i, v).unwrap(),
                    "{v:?}"
                );
            }
            assert_eq!(
                view.facet_counts(i).unwrap(),
                view.facets_by_scan(i).unwrap()
            );
        }
        assert_eq!(view.index_lookup(by_day, &day(40_000)).unwrap().len(), 2);
    };
    same(&e);
    e.checkpoint().unwrap();
    same(&e);
    drop(e);
    let e = Engine::open(
        Arc::new(vfs),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    same(&e);
}

#[test]
fn fts_and_jbm_open_rejects_future_persisted_ts_and_rebuilds() {
    use rizzdb_core::Json;
    use rizzdb_index::fts::FtsIndex;
    use rizzdb_index::json_bitmap::JsonBitmapIndex;
    use rizzdb_log::Vfs;
    use rizzdb_txn::JsonBitmapPred;

    let vfs = Arc::new(SimVfs::new(9191));
    let (fts_id, jbm_id) = {
        let e = Engine::create(
            vfs.clone(),
            EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let (t, _) = e
            .create_table(TableDefInput {
                name: "docs".into(),
                columns: vec![
                    ColumnDef {
                        name: "id".into(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "title".into(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "attrs".into(),
                        data_type: DataType::Json,
                        nullable: true,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (fts_id, _) = e
            .create_fulltext_index("idx_fts", t, vec![ColumnId::new(1)])
            .unwrap();
        let (jbm_id, _) = e
            .create_json_bitmap_index("idx_jbm", t, ColumnId::new(2))
            .unwrap();
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(1),
                Value::text("Titanium Laptop"),
                Value::Json(Json::parse(r#"{"brand":"nord"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        e.checkpoint().unwrap();
        (fts_id, jbm_id)
    };

    // Overwrite both sidecars with valid CRC32C files stamped with `persisted_ts > visible_ts`
    // containing a ghost document (simulating a crash where sidecars outran WAL durability).
    let fts_name = format!("fts-{:08}.fts", fts_id.get());
    let jbm_name = format!("jbm-{:08}.jbm", jbm_id.get());
    let mut ghost_fts = FtsIndex::new();
    ghost_fts.insert_doc(999, "GhostPhantom", "ghost");
    let _ = vfs.remove(&fts_name);
    {
        let mut f = vfs.create(&fts_name).unwrap();
        f.append(&ghost_fts.encode_with_ts(999_999)).unwrap();
        f.sync().unwrap();
    }
    let mut ghost_jbm = JsonBitmapIndex::new();
    ghost_jbm.insert_doc_json(999, Some(&Json::parse(r#"{"brand":"ghost"}"#).unwrap()));
    let _ = vfs.remove(&jbm_name);
    {
        let mut f = vfs.create(&jbm_name).unwrap();
        f.append(&ghost_jbm.encode_with_ts(999_999).unwrap())
            .unwrap();
        f.sync().unwrap();
    }
    vfs.sync_dir().unwrap();

    // Reopen MUST reject `persisted_ts > visible_ts` and rebuild from the recovered table.
    let e = Engine::open(
        vfs,
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        e.fts_search("idx_fts", "ghostphantom", 10)
            .unwrap()
            .total_hits,
        0
    );
    assert_eq!(e.fts_search("idx_fts", "laptop", 10).unwrap().total_hits, 1);

    let ro = e.begin_read_only();
    let ghost_hits = ro
        .json_bitmap_eval(
            jbm_id,
            &[JsonBitmapPred::Values {
                path: "brand",
                values: &[Value::text("ghost")],
            }],
        )
        .unwrap();
    assert!(ghost_hits.is_empty());
    let real_hits = ro
        .json_bitmap_eval(
            jbm_id,
            &[JsonBitmapPred::Values {
                path: "brand",
                values: &[Value::text("nord")],
            }],
        )
        .unwrap();
    assert_eq!(real_hits.len(), 1);
}

#[test]
fn txn_writes_bounded_early_before_commit_section() {
    let vfs = Arc::new(SimVfs::new(6610));
    let cfg = EngineConfig {
        max_transaction_bytes: Some(16 * 1024 * 1024),
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e
        .create_table(TableDefInput {
            name: "blobs".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();

    // Inserting > 16 MiB in one transaction must fail immediately during `insert`,
    // before ever calling `commit()` or acquiring `CommitSection`.
    let big_text = "x".repeat(1024 * 1024); // 1 MiB per row
    let mut tx = e.begin();
    let mut rejected = None;
    for i in 0..20i64 {
        let res = tx.insert(tid, Row::new(vec![Value::Int64(i), Value::text(&big_text)]));
        if let Err(err) = res {
            rejected = Some((i, err));
            break;
        }
    }
    let (at_row, err) = rejected.expect("expected early TransactionTooLarge during insert");
    assert!(
        matches!(err, Error::TransactionTooLarge { .. }),
        "expected TransactionTooLarge, got {err:?}"
    );
    assert!(
        at_row <= 16,
        "must reject right around 16 MiB, not after buffering unbounded rows (at_row={at_row})"
    );
}

#[test]
fn metadata_truncate_table_preserves_mvcc_and_all_indexes_across_reopen() {
    let vfs = Arc::new(SimVfs::new(6611));
    let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    let (tid, _) = e
        .create_table(TableDefInput {
            name: "items".to_owned(),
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
                    name: "title".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (_, _) = e
        .create_ordered_index("idx_items_cat", tid, vec![ColumnId::new(1)], false)
        .unwrap();
    let _ = e
        .create_fulltext_index("idx_items_fts", tid, vec![ColumnId::new(2)])
        .unwrap();
    let _ = e
        .create_json_bitmap_index("idx_items_jbm", tid, ColumnId::new(3))
        .unwrap();

    let mut tx = e.begin();
    for i in 1..=5i64 {
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text("books"),
                Value::text("quantum physics"),
                Value::Json(rizzdb_core::Json::parse(r#"{"brand":"old"}"#).unwrap()),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    // Hold an older MVCC snapshot across metadata-level TRUNCATE TABLE.
    let old_snap = e.begin_read_only();
    let (new_tid, removed, _) = e.truncate_table(tid).unwrap();
    assert_ne!(new_tid, tid);
    assert_eq!(removed, 5);

    // Older snapshot still reads all 5 pre-truncate rows!
    assert_eq!(old_snap.scan(tid).unwrap().len(), 5);
    drop(old_snap);

    // New snapshots see 0 rows, empty FTS, and can insert new rows using the recreated indexes.
    let ro = e.begin_read_only();
    assert_eq!(ro.table("items").unwrap(), new_tid);
    assert!(ro.scan(new_tid).unwrap().is_empty());
    assert_eq!(
        ro.fts_search("idx_items_fts", "quantum", None, 10)
            .unwrap()
            .total_hits,
        0
    );
    drop(ro);

    let mut tx = e.begin();
    tx.insert(
        new_tid,
        Row::new(vec![
            Value::Int64(100),
            Value::text("music"),
            Value::text("symphony orchestra"),
            Value::Json(rizzdb_core::Json::parse(r#"{"brand":"fresh"}"#).unwrap()),
        ]),
    )
    .unwrap();
    tx.commit().unwrap();

    assert_eq!(
        e.fts_search("idx_items_fts", "symphony", 10)
            .unwrap()
            .total_hits,
        1
    );
    let new_jbm = e.begin_read_only().index("idx_items_jbm").unwrap();
    assert_eq!(
        e.begin_read_only()
            .json_bitmap_eval(
                new_jbm,
                &[rizzdb_txn::JsonBitmapPred::Values {
                    path: "brand",
                    values: &[Value::text("fresh")],
                }],
            )
            .unwrap()
            .len(),
        1
    );

    // Reopen must recover the truncated table and all its recreated indexes cleanly.
    drop(e);
    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    let ro = reopened.begin_read_only();
    let reopened_tid = ro.table("items").unwrap();
    assert_eq!(ro.scan(reopened_tid).unwrap().len(), 1);
    assert_eq!(
        ro.fts_search("idx_items_fts", "symphony", None, 10)
            .unwrap()
            .total_hits,
        1
    );
}

#[test]
fn bitmap_index_reclaims_churned_value_codes_and_respects_engine_max_index_codes() {
    use rizzdb_txn::{Lifecycle, Step};

    let vfs = Arc::new(SimVfs::new(4301));
    let e = Engine::create(
        vfs,
        EngineConfig {
            max_index_codes: 8,
            rebuild_backoff: std::time::Duration::ZERO,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (tid, _) = e
        .create_table(TableDefInput {
            name: "tags".to_owned(),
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
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (idx, _) = e.create_index("idx_tag", tid, ColumnId::new(1)).unwrap();
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));

    // Insert 4 initial rows (4 distinct values <= max_index_codes = 8).
    let mut row_ids = Vec::new();
    {
        let mut tx = e.begin();
        for i in 0..4i64 {
            let val = format!("round-00-row-{i}-{}", "x".repeat(200));
            let rid = tx
                .insert(tid, Row::new(vec![Value::Int64(i), Value::text(&val)]))
                .unwrap();
            row_ids.push((i, rid));
        }
        tx.commit().unwrap();
    }

    // Churn 25 rounds (100 new distinct strings total >> max_index_codes = 8), pruning obsolete
    // MVCC versions each round so unused value codes and string_bytes are reclaimed and reused.
    let mut baseline_index_bytes = 0usize;
    for round in 1..=25u32 {
        // Prune previous round's superseded versions before inserting 4 new distinct values so live
        // + unpruned distinct codes stay <= 8.
        e.gc();
        while e.maintain() == Step::Progress {}
        assert_eq!(
            e.index_lifecycle(idx),
            Some(Lifecycle::Attached),
            "index must stay attached on round {round} when unused value codes are reclaimed"
        );
        if round == 3 {
            baseline_index_bytes = e.representation_bytes().indexes;
        }
        let mut tx = e.begin();
        for &(i, rid) in &row_ids {
            let val = format!("round-{round:02}-row-{i}-{}", "y".repeat(200));
            tx.update(tid, rid, Row::new(vec![Value::Int64(i), Value::text(&val)]))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    e.gc();
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(idx), Some(Lifecycle::Attached));
    let final_index_bytes = e.representation_bytes().indexes;
    assert!(
        final_index_bytes <= baseline_index_bytes * 2,
        "reclaimed string_bytes must stay bounded under churn (baseline={baseline_index_bytes}, final={final_index_bytes})"
    );

    // Verify exact indexed lookup on the latest churned value.
    let probe_val = Value::text(&format!("round-25-row-2-{}", "y".repeat(200)));
    let hits = e.begin_read_only().index_lookup(idx, &probe_val).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].1.values()[0], Value::Int64(2));

    // Exceeding `max_index_codes = 8` with 10 simultaneously live distinct values must NOT panic:
    // the synchronous apply disconnects the bitmap index cleanly and fallback scans stay exact.
    {
        let mut tx = e.begin();
        for i in 10..20i64 {
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("live-distinct-{i}")),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    assert_ne!(
        e.index_lifecycle(idx),
        Some(Lifecycle::Attached),
        "exceeding max_index_codes must disconnect the bitmap index without panicking"
    );
    for _ in 0..8 {
        if e.index_lifecycle(idx) == Some(Lifecycle::Failed) {
            break;
        }
        let _ = e.maintain();
    }
    assert_eq!(
        e.index_lifecycle(idx),
        Some(Lifecycle::Failed),
        "handover rebuild above max_index_codes must fail cleanly without panicking"
    );
    assert_eq!(e.begin_read_only().scan(tid).unwrap().len(), 14);
}
