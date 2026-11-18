//! Phase 24 (item 9, exit 3): `nexdb_query::facets` and its three paths. Every path answers a
//! facet query like counting the rows the forced row path's filter returns (Invariant 1), on
//! the reference, LSM and column-primary storages, with own writes and at pinned snapshots;
//! a filter on a counted column is never excluded; a counted or selected column without a
//! bitmap index makes the automatic choice `Scan`; `NotCovered` on the automatic `Bitmap`
//! path falls back to `Scan`; `explain_facets` names the path.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use nexdb_core::query::{AccessPath, Expr, Query, col, lit};
use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_query::{FacetPath, FacetQuery, execute, explain_facets, facets};
use nexdb_txn::{Engine, EngineConfig, RowStorage, Txn};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// `t(id Int64 PK, a Int64, b Text, c Date, e Int64)`; bitmap indexes on `a`, `b`, `c`; `e`
/// is unindexed.
fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("id", DataType::Int64),
            col("a", DataType::Int64),
            col("b", DataType::Text),
            col("c", DataType::Date),
            col("e", DataType::Int64),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

const NAMES: [&str; 5] = ["id", "a", "b", "c", "e"];

/// The value `v` of slot `c` (`a`–`e`, values `0..5`).
fn value(c: usize, v: i64) -> Value {
    match c {
        2 => Value::text(&format!("x{v}")),
        3 => Value::date_days(i32::try_from(v).unwrap()).unwrap(),
        _ => Value::Int64(v),
    }
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    for c in 1..=4 {
        values.push(value(c, rng.random_range(0..5)));
    }
    Row::new(values)
}

fn engine(storage: RowStorage, seed: u64, test: nexdb_txn::TestHooks) -> (Engine, TableId) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            test,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let indexes: Vec<IndexId> = (1..=3)
        .map(|c| {
            e.create_index(&format!("t_{}", NAMES[c]), t, ColumnId::new(c as u16))
                .unwrap()
                .0
        })
        .collect();
    for i in &indexes {
        assert!(e.wait_for_index(*i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t)
}

fn write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..6) {
            0 => tx.delete(t, id).unwrap(),
            1..=2 => tx.update(t, id, random_row(rng, k)).unwrap(),
            _ => {
                let c = rng.random_range(1..=4);
                tx.update_columns(
                    t,
                    id,
                    &[(ColumnId::new(c as u16), value(c, rng.random_range(0..5)))],
                )
                .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng) {
    let mut tx = e.begin();
    for _ in 0..rng.random_range(1..=4) {
        let k = rng.random_range(0..40);
        write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

/// One random filter conjunct: an equality or an `OR` of equalities on an indexed column
/// (bitmap-answerable), or a residual one (on the unindexed `e`, a range, an `OR` across
/// columns, a `NOT`).
fn conjunct(rng: &mut ChaCha8Rng) -> Expr {
    let c = rng.random_range(1..=3);
    let v = |rng: &mut ChaCha8Rng| lit(value(c, rng.random_range(0..5)));
    match rng.random_range(0..10) {
        0..=3 => col(NAMES[c]).eq(v(rng)),
        4..=5 => col(NAMES[c]).eq(v(rng)).or(col(NAMES[c]).eq(v(rng))),
        6 => col("e").lt(lit(rng.random_range(1..5_i64))),
        7 => col(NAMES[c]).lt(v(rng)),
        8 => col(NAMES[c]).eq(v(rng)).or(col("e").eq(lit(1_i64))),
        _ => !col("e").eq(lit(rng.random_range(0..5_i64))),
    }
}

fn random_facet_query(rng: &mut ChaCha8Rng) -> FacetQuery {
    let mut q = FacetQuery::table("t");
    for _ in 0..rng.random_range(0..=3) {
        q = q.filter(conjunct(rng));
    }
    // Rarely a selection or count on the unindexed `e` (the automatic choice is then `Scan`).
    let columns: &[usize] = if rng.random_bool(0.1) {
        &[1, 2, 3, 4]
    } else {
        &[1, 2, 3]
    };
    for &c in columns {
        if rng.random_bool(0.4) {
            let values = (0..rng.random_range(1..=3))
                .map(|_| value(c, rng.random_range(0..6)))
                .collect();
            q = q.select(NAMES[c], values);
        }
    }
    for &c in columns {
        if rng.random_bool(0.6) {
            q = q.count(NAMES[c]);
        }
    }
    q
}

/// The counts of `q` from the forced row path's rows under its filter (an oracle that shares
/// no code with `facets`): per counted column, the rows meeting every selection on another
/// column; `matched`, the rows meeting all.
fn oracle(tx: &Txn<'_>, q: &FacetQuery) -> (usize, Vec<Vec<(Value, usize)>>) {
    let mut query = Query::table("t").force_access_path(AccessPath::Row);
    query.filter.clone_from(&q.filter);
    let rows = execute(tx, &query).unwrap().to_rows();
    let slot = |name: &str| NAMES.iter().position(|n| *n == name).unwrap();
    let meets = |row: &[Value], skip: Option<&str>| {
        q.selections
            .iter()
            .filter(|(c, _)| Some(c.as_str()) != skip)
            .all(|(c, values)| values.contains(&row[slot(c)]))
    };
    let matched = rows.iter().filter(|r| meets(r, None)).count();
    let columns = q
        .counts
        .iter()
        .map(|c| {
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for r in rows.iter().filter(|r| meets(r, Some(c))) {
                *counts.entry(r[slot(c)].clone()).or_default() += 1;
            }
            counts.into_iter().collect()
        })
        .collect();
    (matched, columns)
}

/// Every path for `q` answers like the oracle; returns the automatic path.
fn check(tx: &Txn<'_>, q: &FacetQuery, what: &str) -> FacetPath {
    let want = oracle(tx, q);
    let (got, auto) = facets(tx, q).unwrap();
    assert_eq!(
        (got.matched, got.columns),
        want,
        "{what} auto {auto:?}: {q:?}"
    );
    for path in [FacetPath::Bitmap, FacetPath::Fetch, FacetPath::Scan] {
        match facets(tx, &q.clone().force(path)) {
            // A path that cannot answer `q` (a residual on `Bitmap`, a column without a
            // bitmap index, or no index at all) refuses it.
            Err(Error::InvalidQuery { .. }) if path != FacetPath::Scan => {}
            got => {
                let (got, answered) = got.unwrap();
                assert_eq!(answered, path, "{what}");
                assert_eq!((got.matched, got.columns), want, "{what} {path:?}: {q:?}");
            }
        }
    }
    auto
}

macro_rules! on_storages {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[test]
            fn reference() {
                super::$name(nexdb_txn::RowStorage::Reference);
            }
            #[test]
            fn lsm() {
                super::$name(nexdb_txn::RowStorage::Lsm);
            }
            #[test]
            fn column() {
                super::$name(nexdb_txn::RowStorage::Column);
            }
        }
    )*};
}

/// The path-equality property test (item 9, exit 3): random histories, then facet queries at a
/// pinned snapshot, the current one and in a transaction with own writes; every path equals
/// the oracle, and each automatic path occurs.
fn facet_paths_equal_the_oracle(storage: RowStorage) {
    nexdb_model::seed::for_each_seed(4, |seed| {
        let (e, t) = engine(storage, seed, nexdb_txn::TestHooks::default());
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..40 {
            commit_random(&e, t, &mut rng);
        }
        let mut paths: BTreeMap<String, usize> = BTreeMap::new();
        for round in 0..4 {
            let pinned = e.begin_read_only();
            for _ in 0..8 {
                commit_random(&e, t, &mut rng);
            }
            if rng.random_bool(0.3) {
                e.gc();
                e.maintain();
            }
            let mut tx = e.begin();
            for _ in 0..rng.random_range(1..6) {
                let k = rng.random_range(0..45);
                write(&mut tx, t, &mut rng, k);
            }
            let current = e.begin_read_only();
            for q in 0..15 {
                let query = random_facet_query(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("{storage:?} seed {seed} round {round} q {q} {what}");
                    *paths
                        .entry(format!("{:?}", check(txn, &query, &what)))
                        .or_default() += 1;
                }
            }
        }
        // The column-primary table's fraction keeps the automatic `Fetch` to estimates near
        // zero on tables this small, so only `Bitmap` and `Scan` are required there.
        let required: &[&str] = if storage == RowStorage::Column {
            &["Bitmap", "Scan"]
        } else {
            &["Bitmap", "Fetch", "Scan"]
        };
        for p in required {
            assert!(
                paths.get(*p).copied().unwrap_or(0) >= 5,
                "{storage:?} seed {seed}: automatic paths {paths:?}"
            );
        }
    });
}

on_storages!(facet_paths_equal_the_oracle);

/// Ten rows `(id, a = id % 3, b = 'x' || id % 2, c = day id % 4, e = id % 5)`.
fn small(storage: RowStorage, test: nexdb_txn::TestHooks) -> Engine {
    let (e, t) = engine(storage, 3, test);
    let mut tx = e.begin();
    for id in 0..10_i64 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                value(1, id % 3),
                value(2, id % 2),
                value(3, id % 4),
                value(4, id % 5),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    for i in e.begin().indexes_of(t) {
        assert!(e.wait_for_index(i.id, e.visible_ts(), Duration::from_secs(60)));
    }
    e
}

/// Exit 2's case on the three paths: a filter on a counted column is applied to that column's
/// counts (`a = 1` counts only `a = 1`), while a selection on it is not (disjunctive).
#[test]
fn a_filter_on_a_counted_column_is_never_excluded() {
    let e = small(RowStorage::Lsm, nexdb_txn::TestHooks::default());
    let tx = e.begin();
    let filtered = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .count("a");
    let selected = FacetQuery::table("t")
        .select("a", vec![Value::Int64(1)])
        .count("a");
    // The residual `e < 4` keeps the `Fetch` path's filter non-trivial.
    let fetched = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .filter(col("e").lt(lit(4_i64)))
        .count("a");
    for path in [FacetPath::Bitmap, FacetPath::Fetch, FacetPath::Scan] {
        if path != FacetPath::Fetch {
            let (counts, _) = facets(&tx, &filtered.clone().force(path)).unwrap();
            assert_eq!(counts.columns, vec![vec![(Value::Int64(1), 3)]], "{path:?}");
            assert_eq!(counts.matched, 3);
            let (counts, _) = facets(&tx, &selected.clone().force(path)).unwrap();
            assert_eq!(
                counts.columns,
                vec![vec![
                    (Value::Int64(0), 4),
                    (Value::Int64(1), 3),
                    (Value::Int64(2), 3)
                ]],
                "{path:?}"
            );
            assert_eq!(counts.matched, 3);
        }
        if path != FacetPath::Bitmap {
            // `a = 1`: ids 1, 4, 7; `e < 4` drops 4.
            let (counts, _) = facets(&tx, &fetched.clone().force(path)).unwrap();
            assert_eq!(counts.columns, vec![vec![(Value::Int64(1), 2)]], "{path:?}");
        }
    }
}

/// A selected or counted column without a bitmap index: the automatic choice is `Scan`, the
/// forced `Bitmap` and `Fetch` refuse it; a residual refuses a forced `Bitmap`; two selections
/// on one column and a value its type does not admit are refused on every path.
#[test]
fn unindexed_columns_and_request_errors() {
    let e = small(RowStorage::Lsm, nexdb_txn::TestHooks::default());
    let tx = e.begin();
    for q in [
        FacetQuery::table("t").count("e"),
        FacetQuery::table("t")
            .select("e", vec![Value::Int64(1)])
            .count("a"),
    ] {
        let (counts, path) = facets(&tx, &q).unwrap();
        assert_eq!(path, FacetPath::Scan);
        assert_eq!(counts.rows_fetched, 10, "the scan's rows");
        for forced in [FacetPath::Bitmap, FacetPath::Fetch] {
            assert!(matches!(
                facets(&tx, &q.clone().force(forced)),
                Err(Error::InvalidQuery { .. })
            ));
        }
    }
    let residual = FacetQuery::table("t")
        .filter(col("e").lt(lit(2_i64)))
        .count("a");
    assert!(matches!(
        facets(&tx, &residual.force(FacetPath::Bitmap)),
        Err(Error::InvalidQuery { .. })
    ));
    let twice = FacetQuery::table("t")
        .select("a", vec![Value::Int64(1)])
        .select("a", vec![Value::Int64(2)])
        .count("b");
    let inadmissible = FacetQuery::table("t")
        .select("a", vec![Value::text("x")])
        .count("b");
    for path in [None, Some(FacetPath::Bitmap), Some(FacetPath::Scan)] {
        for q in [&twice, &inadmissible] {
            let mut q = q.clone();
            q.force = path;
            assert!(
                matches!(facets(&tx, &q), Err(Error::InvalidQuery { .. })),
                "{path:?}"
            );
        }
    }
    assert!(matches!(
        facets(&tx, &FacetQuery::table("t").count("zz")),
        Err(Error::UnknownColumnName { .. })
    ));
}

/// `NotCovered` on the automatic `Bitmap` path (the index rebuilt just before the call's
/// capture) falls back to `Scan`, with the same counts; on the automatic `Fetch` path too.
#[test]
fn not_covered_on_an_automatic_bitmap_path_falls_back_to_scan() {
    let hook = nexdb_txn::testing::FacetCaptureHook::new();
    let e = Arc::new(small(
        RowStorage::Lsm,
        nexdb_txn::TestHooks {
            facet_capture: Some(hook.clone()),
            ..nexdb_txn::TestHooks::default()
        },
    ));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (weak, flag) = (Arc::downgrade(&e), armed.clone());
    hook.set(Some(Arc::new(move |i, phase| {
        if phase == nexdb_txn::testing::FacetCapture::Before
            && flag.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            weak.upgrade().expect("the engine").rebuild_index(i);
        }
    })));
    let bitmap = FacetQuery::table("t")
        .filter(col("b").eq(lit("x0")))
        .select("c", vec![value(3, 1), value(3, 2)])
        .count("a")
        .count("c");
    // 3 candidates of 10 rows (`a = 1`), within the row fraction.
    let fetch = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .filter(col("e").lt(lit(4_i64)))
        .count("b")
        .count("c");
    for (q, planned) in [(bitmap, FacetPath::Bitmap), (fetch, FacetPath::Fetch)] {
        let tx = e.begin_read_only();
        assert_eq!(facets(&tx, &q).unwrap().1, planned, "{q:?}");
        let want = facets(&tx, &q.clone().force(FacetPath::Scan)).unwrap().0;
        armed.store(true, std::sync::atomic::Ordering::Relaxed);
        let (got, path) = facets(&tx, &q).unwrap();
        assert!(
            !armed.load(std::sync::atomic::Ordering::Relaxed),
            "the hook fired"
        );
        assert_eq!(path, FacetPath::Scan, "{planned:?} fell back");
        assert_eq!((got.matched, got.columns), (want.matched, want.columns));
        drop(tx);
        while e.maintain() != nexdb_txn::Step::Idle {}
        let ts = e.visible_ts();
        let tx = e.begin();
        for i in tx.indexes_of(tx.table("t").unwrap()) {
            assert!(e.wait_for_index(i.id, ts, Duration::from_secs(60)));
        }
    }
}

/// `explain_facets` goldens: the path, the conditions, the selections and the filter the path
/// evaluates.
#[test]
fn explain_facets_names_the_path() {
    let e = small(RowStorage::Lsm, nexdb_txn::TestHooks::default());
    let tx = e.begin();
    let base = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)).or(col("a").eq(lit(2_i64))))
        .select("b", vec![Value::text("x0")])
        .count("b")
        .count("c");
    assert_eq!(
        explain_facets(&tx, &base).unwrap(),
        "Facets Bitmap t counts=[b, c]\n  Conditions t_a in (1, 2)\n  Selections b in ('x0')\n"
    );
    // `a = 1` holds 3 of the 10 rows, `E_b` and `E_all` both (no selection on `b` or `c`).
    let fetch = FacetQuery::table("t")
        .filter(col("a").eq(lit(1_i64)))
        .filter(col("e").lt(lit(3_i64)))
        .count("b")
        .count("c");
    assert_eq!(
        explain_facets(&tx, &fetch).unwrap(),
        "Facets Fetch t counts=[b, c] est=3\n  Conditions t_a in (1)\n  Filter (e < 3)\n"
    );
    // With the selection on `b`, `E_b` (6 rows) and `E_all` (at most 5) are two terms, 11
    // capped at the table's 10 rows: beyond the row fraction, so `Scan`.
    let residual = base.clone().filter(col("e").lt(lit(3_i64)));
    assert_eq!(
        explain_facets(&tx, &residual).unwrap(),
        "Facets Scan t counts=[b, c] est=10\n  Selections b in ('x0')\n  Filter (((a = 1) OR (a = 2)) AND (e < 3))\n"
    );
    assert_eq!(
        explain_facets(&tx, &residual.force(FacetPath::Scan)).unwrap(),
        "Facets Scan t counts=[b, c] (forced)\n  Selections b in ('x0')\n  Filter (((a = 1) OR (a = 2)) AND (e < 3))\n"
    );
    assert_eq!(
        explain_facets(&tx, &FacetQuery::table("t").count("e")).unwrap(),
        "Facets Scan t counts=[e]\n"
    );
}
