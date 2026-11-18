//! Phase 24 (item 8a, exit 3): the planner's bitmap scan. Conditions are equalities and `OR`s
//! of equalities on columns with a bitmap index, intersected over several indexes; the
//! residual keeps every other conjunct. Every path the planner offers answers like the row
//! path (Invariant 1), on the reference, LSM and column-primary storages, with own writes and
//! at pinned snapshots.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use nexdb_core::query::{AccessPath, Expr, Query, col, count_star, lit};
use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_query::{Reader, execute, execute_traced, explain};
use nexdb_txn::{Engine, EngineConfig, RowStorage, Txn};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// `t(id Int64 PK, a Int64, b Text, c Date, d Decimal(8, 2), e Int64, f Float64 NULL)`; bitmap
/// indexes on `a`, `b`, `c`, `d`.
fn table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("a", DataType::Int64, false),
            col("b", DataType::Text, false),
            col("c", DataType::Date, false),
            col("d", DataType::decimal(8, 2).unwrap(), false),
            col("e", DataType::Int64, false),
            col("f", DataType::Float64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// The value `v` of slot `c` (`a`–`e`; small domains).
fn value(c: usize, v: i64) -> Value {
    match c {
        2 => Value::text(&format!("x{v}")),
        3 => Value::date_days(i32::try_from(v).unwrap()).unwrap(),
        4 => Value::decimal(v * 25, 2).unwrap(),
        _ => Value::Int64(v),
    }
}

const NAMES: [&str; 7] = ["id", "a", "b", "c", "d", "e", "f"];

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    for c in 1..=5 {
        values.push(value(c, rng.random_range(0..4)));
    }
    values.push(if rng.random_bool(0.2) {
        Value::Null
    } else {
        Value::float(f64::from(rng.random_range(-3..3)))
    });
    Row::new(values)
}

fn engine(storage: RowStorage, seed: u64) -> (Engine, TableId, Vec<IndexId>) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let indexes = (1..=4)
        .map(|c| {
            e.create_index(&format!("t_{}", NAMES[c]), t, ColumnId::new(c as u16))
                .unwrap()
                .0
        })
        .collect::<Vec<_>>();
    for i in &indexes {
        assert!(e.wait_for_index(*i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t, indexes)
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
                let c = rng.random_range(1..=5);
                tx.update_columns(
                    t,
                    id,
                    &[(ColumnId::new(c as u16), value(c, rng.random_range(0..4)))],
                )
                .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng) {
    let mut tx = e.begin();
    let mut keys: Vec<i64> = (0..rng.random_range(1..=4))
        .map(|_| rng.random_range(0..40))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    for k in keys {
        write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

/// One random conjunct: an equality or an `OR` of equalities on one column (a bitmap
/// condition on `a`–`d`, a plain one on `e`), a range, an `OR` across columns, a `NOT`, or a
/// predicate on the nullable `f`.
fn conjunct(rng: &mut ChaCha8Rng) -> Expr {
    let c = rng.random_range(1..=5);
    let v = |rng: &mut ChaCha8Rng| lit(value(c, rng.random_range(0..5)));
    match rng.random_range(0..10) {
        0..=3 => col(NAMES[c]).eq(v(rng)),
        4..=5 => {
            let mut e = col(NAMES[c]).eq(v(rng));
            for _ in 0..rng.random_range(1..=2) {
                e = e.or(col(NAMES[c]).eq(v(rng)));
            }
            e
        }
        6 => col(NAMES[c]).lt(v(rng)),
        7 => {
            let other = rng.random_range(1..=5);
            col(NAMES[c])
                .eq(v(rng))
                .or(col(NAMES[other]).eq(lit(value(other, 1))))
        }
        8 => !col(NAMES[c]).eq(v(rng)),
        _ => col("f").ge(lit(Value::float(0.0))),
    }
}

fn random_query(rng: &mut ChaCha8Rng) -> Query {
    let mut q = Query::table("t");
    for _ in 0..rng.random_range(1..=3) {
        q = q.filter(conjunct(rng));
    }
    match rng.random_range(0..3) {
        0 => q,
        1 => q.select(["id", "b", "e"]),
        _ => q.group_by(["a"]).agg(count_star()),
    }
}

/// Every path the planner offers for `q` (automatic and forced) answers like the forced row
/// path; returns whether the automatic plan or the forced index plan was a bitmap scan.
fn check(e: &Engine, tx: &Txn<'_>, indexes: &[IndexId], q: &Query, what: &str) -> bool {
    let row = execute(tx, &q.clone().force_access_path(AccessPath::Row));
    let mut bitmap = false;
    for force in [
        None,
        Some(AccessPath::Index),
        Some(AccessPath::TableColumns),
    ] {
        let mut forced = q.clone();
        forced.force = force;
        if force == Some(AccessPath::Index) {
            let ts = tx.snapshot().read_ts;
            for i in indexes {
                e.wait_for_index(*i, ts, Duration::from_secs(5));
            }
        }
        match execute_traced(tx, &forced) {
            Err(Error::AccessPathUnavailable { .. }) => {}
            Err(Error::NotCovered { .. }) if force.is_some() => {}
            got => {
                assert_eq!(got.map(|(r, _)| r), row.clone(), "{what} {force:?}: {q:?}");
                let text = explain(tx, &forced).unwrap().to_string();
                bitmap |= text.contains("BitmapScan");
            }
        }
    }
    bitmap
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

/// The property test of exit 3 (item 8a): random histories, then queries at a pinned
/// snapshot, the current one and in a transaction with own writes; every offered path equals
/// the row path, and some plans are bitmap scans over several conditions.
fn bitmap_plans_equal_the_row_path(storage: RowStorage) {
    nexdb_model::seed::for_each_seed(4, |seed| {
        let (e, t, indexes) = engine(storage, seed);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for _ in 0..40 {
            commit_random(&e, t, &mut rng);
        }
        let mut bitmaps = 0;
        for round in 0..5 {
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
                let query = random_query(&mut rng);
                for (txn, what) in [(&pinned, "pinned"), (&current, "current"), (&tx, "own")] {
                    let what = format!("{storage:?} seed {seed} round {round} q {q} {what}");
                    bitmaps += usize::from(check(&e, txn, &indexes, &query, &what));
                }
            }
        }
        assert!(bitmaps > 50, "seed {seed}: {bitmaps} bitmap plans");
    });
}

on_storages!(bitmap_plans_equal_the_row_path);

/// Item 8a: conditions and the residual, in `explain`. An equality and an `OR` of equalities
/// on two indexed columns become one bitmap scan of both; a range, an equality on the
/// unindexed `e` and an `OR` across columns stay in the residual; an exactly answered
/// conjunct leaves it, also for the `Date` and `Decimal` columns.
#[test]
fn bitmap_conditions_and_the_residual_in_explain() {
    let (e, _, _) = engine(RowStorage::Reference, 1);
    let text = |q: Query| explain(&e.begin(), &q).unwrap().to_string();
    assert_eq!(
        text(
            Query::table("t")
                .filter(col("a").eq(lit(1)).or(col("a").eq(lit(2))))
                .filter(col("b").eq(lit("x1")))
                .select(["id"])
        ),
        "Project [id]\n  BitmapScan t_a in (1, 2) ∧ t_b in ('x1') est=0\n"
    );
    assert_eq!(
        text(
            Query::table("t")
                .filter(col("a").eq(lit(1)))
                .filter(col("e").eq(lit(2)))
                .filter(col("a").lt(lit(3)))
                .filter(col("b").eq(lit("x1")).or(col("c").eq(lit(value(3, 1)))))
                .select(["id"])
        ),
        "Project [id]\n  Filter (((e = 2) AND (a < 3)) AND ((b = 'x1') OR (c = date'1970-01-02')))\n    BitmapScan t_a in (1) est=0\n"
    );
    assert_eq!(
        text(
            Query::table("t")
                .filter(col("c").eq(lit(value(3, 2))))
                .filter(
                    col("d")
                        .eq(lit(value(4, 1)))
                        .or(col("d").eq(lit(value(4, 3))))
                )
                .select(["id"])
        ),
        "Project [id]\n  BitmapScan t_c in (date'1970-01-03') ∧ t_d in (decimal'0.25', decimal'0.75') est=0\n"
    );
    // The primary-key point keeps priority; its bitmap conjunct stays residual.
    assert_eq!(
        text(
            Query::table("t")
                .filter(col("id").eq(lit(3)))
                .filter(col("a").eq(lit(1)))
                .select(["id"])
        ),
        "Project [id]\n  Filter ((id = 3) AND (a = 1))\n    RowPointLookup t key=3\n"
    );
    // No bitmap condition: a forced index path is unavailable.
    assert_eq!(
        execute(
            &e.begin(),
            &Query::table("t")
                .filter(col("e").eq(lit(1)))
                .force_access_path(AccessPath::Index)
        ),
        Err(Error::AccessPathUnavailable {
            path: AccessPath::Index
        })
    );
}

/// Item 8b: `a`'s value of row `id` in the rule tables: 0 for 95 rows, 1 for 105, 2 for 290,
/// 3 for 310, 5 for 150, 4 for 50; `b` is 0 for the first 150 rows (disjoint from `a = 5`).
fn rule_a(id: i64) -> i64 {
    match id {
        0..95 => 0,
        95..200 => 1,
        200..490 => 2,
        490..800 => 3,
        800..950 => 5,
        _ => 4,
    }
}

/// Item 8b: an LSM engine with three tables of the same 1 000 rows `(id, a, b, e)`: `tr`
/// (row table), `tp` (row table with a projection of every column) and `tc`
/// (column-primary), each with bitmap indexes on `a` and `b` built after the load (clean), and
/// an ordered index on `tr(e)`.
fn rule_engine() -> Engine {
    let e = Engine::create(
        Arc::new(SimVfs::new(8)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            column_primary_tables: vec!["tc".to_owned()],
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    for name in ["tr", "tp", "tc"] {
        let (t, _) = e
            .create_table(TableDefInput {
                name: name.to_owned(),
                columns: vec![col("id"), col("a"), col("b"), col("e")],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let mut tx = e.begin();
        for id in 0..1_000_i64 {
            let b = i64::from(id >= 150);
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(rule_a(id)),
                    Value::Int64(b),
                    Value::Int64(id % 10),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        for (c, column) in [(1_u16, "a"), (2, "b")] {
            let (i, _) = e
                .create_index(&format!("{name}_{column}"), t, ColumnId::new(c))
                .unwrap();
            assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
        }
        if name == "tp" {
            let (p, _) = e
                .create_projection("tp_p", t, (0..4).map(ColumnId::new).collect())
                .unwrap();
            assert!(e.wait_for_coverage(p, e.visible_ts(), Duration::from_secs(60)));
        }
        if name == "tr" {
            let (i, _) = e
                .create_ordered_index("tr_e", t, vec![ColumnId::new(3)], false)
                .unwrap();
            e.wait_index_ready(i, Duration::from_secs(60)).unwrap();
        }
    }
    e
}

/// The plan's text and the query's result equal to the forced row path's.
fn planned(tx: &Txn<'_>, q: &Query) -> String {
    let row = execute(tx, &q.clone().force_access_path(AccessPath::Row)).unwrap();
    assert_eq!(execute(tx, q).unwrap(), row, "{q:?}");
    explain(tx, q).unwrap().to_string()
}

/// Item 8b (exit 3, spec "The selectivity rule"): around each fraction, per alternative. The
/// table's rows bound is 1 000 (clean indexes); a candidates bound at most 0.1 × 1 000 takes the
/// bitmap scan against a projection or the table-columns scan, at most 0.3 × 1 000 against
/// the row path; just above, the alternative.
#[test]
fn the_selectivity_rule_chooses_by_fraction_and_alternative() {
    assert!((nexdb_query::BITMAP_MAX_FRACTION_ROW - 0.3).abs() < f64::EPSILON);
    assert!((nexdb_query::BITMAP_MAX_FRACTION_COLUMN - 0.1).abs() < f64::EPSILON);
    let e = rule_engine();
    let tx = e.begin_read_only();
    let q = |t: &str, a: i64| {
        Query::table(t)
            .filter(col("a").eq(lit(a)))
            .select(["id", "a"])
    };
    // Column-primary: the table-columns scan, fraction 0.1.
    assert!(planned(&tx, &q("tc", 0)).contains("BitmapScan tc_a in (0) est=95"));
    assert!(planned(&tx, &q("tc", 1)).contains("TableColumnsScan tc"));
    // A covering projection: fraction 0.1.
    assert!(planned(&tx, &q("tp", 0)).contains("BitmapScan tp_a in (0) est=95"));
    assert!(planned(&tx, &q("tp", 1)).contains("ColumnScan tp_p"));
    // The row path: fraction 0.3.
    assert!(planned(&tx, &q("tr", 2)).contains("BitmapScan tr_a in (2) est=290"));
    assert!(planned(&tx, &q("tr", 3)).contains("RowScan tr"));
    // `a = 0 OR a = 1` is one condition of 200 candidates: a row table takes it, a
    // column-primary one does not.
    let or = |t: &str| {
        Query::table(t)
            .filter(col("a").eq(lit(0)).or(col("a").eq(lit(1))))
            .select(["id"])
    };
    assert!(planned(&tx, &or("tr")).contains("BitmapScan tr_a in (0, 1) est=200"));
    assert!(planned(&tx, &or("tc")).contains("TableColumnsScan tc"));
    // A forced index path takes the bitmap scan whatever the estimate (and estimates nothing).
    let forced = q("tc", 3).force_access_path(AccessPath::Index);
    assert!(planned(&tx, &forced).contains("BitmapScan tc_a in (3) (forced)"));
}

/// Item 8b (exit 3): the primary-key and ordered-index rules keep priority and capture no
/// bitmap root (`IndexStats::estimate_captures` unchanged); a query the bitmap rule decides
/// captures one root per condition.
#[test]
fn key_and_ordered_plans_capture_no_bitmap_root() {
    let e = rule_engine();
    let tx = e.begin_read_only();
    let captures = || {
        e.index_stats()
            .estimate_captures
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = captures();
    let point = Query::table("tr")
        .filter(col("id").eq(lit(3)))
        .filter(col("a").eq(lit(0)));
    assert!(planned(&tx, &point).contains("RowPointLookup tr key=3"));
    let ordered = Query::table("tr")
        .filter(col("e").eq(lit(4)))
        .filter(col("a").eq(lit(0)))
        .select(["id"]);
    assert!(planned(&tx, &ordered).contains("OrderedIndex tr_e"));
    // A column-primary table's key range keeps its priority too.
    let range = Query::table("tc")
        .filter(col("id").lt(lit(50)))
        .filter(col("a").eq(lit(0)));
    assert!(planned(&tx, &range).contains("RowRangeScan tc"));
    assert_eq!(captures(), before, "no bitmap root captured");
    let bitmap = Query::table("tr")
        .filter(col("a").eq(lit(2)))
        .filter(col("b").eq(lit(1)));
    let text = planned(&tx, &bitmap);
    assert!(
        text.contains("BitmapScan tr_a in (2) ∧ tr_b in (1) est=290"),
        "{text}"
    );
    // `planned` plans twice (`execute`, `explain`): two roots each time.
    assert_eq!(captures(), before + 4);
}

/// Item 8b, the known limits (spec "Known limits"), as tests of today's behavior.
#[test]
fn the_selectivity_rules_known_limits() {
    let e = rule_engine();
    // The estimate is the smallest condition's cardinality: `a = 5` and `b = 0` select 150 rows
    // each and none together, yet the column-primary table's scan is kept.
    let tx = e.begin_read_only();
    let disjoint = Query::table("tc")
        .filter(col("a").eq(lit(5)))
        .filter(col("b").eq(lit(0)))
        .select(["id"]);
    assert!(planned(&tx, &disjoint).contains("TableColumnsScan tc"));
    assert_eq!(execute(&tx, &disjoint).unwrap().row_count(), 0);
    // A row table's key range is the alternative: rejected, the plan is the range with the
    // bitmap conjunct residual; accepted, the range conjunct is residual.
    let ranged = |a: i64| {
        Query::table("tr")
            .filter(col("id").lt(lit(900)))
            .filter(col("a").eq(lit(a)))
            .select(["id"])
    };
    let text = planned(&tx, &ranged(3));
    assert!(
        text.contains("RowRangeScan tr") && text.contains("(a = 3)"),
        "{text}"
    );
    let text = planned(&tx, &ranged(2));
    assert!(
        text.contains("BitmapScan tr_a in (2) est=290") && text.contains("(id < 900)"),
        "{text}"
    );
    // The ordered-index rule keeps precedence over a more selective bitmap condition.
    let ordered = Query::table("tr")
        .filter(col("e").eq(lit(1)))
        .filter(col("a").eq(lit(0)))
        .select(["id"]);
    assert!(planned(&tx, &ordered).contains("OrderedIndex tr_e"));
    drop(tx);
    // A condition whose index does not cover the snapshot now (here dropped after it) is left
    // out of the scan, and its conjunct stays residual; with no covered condition the plan is
    // the alternative.
    let pinned = e.begin_read_only();
    let tc = pinned.table_id("tc").unwrap();
    let b_index = pinned
        .indexes_of(tc)
        .into_iter()
        .find(|i| i.name == "tc_b")
        .unwrap();
    e.drop_index(b_index.id).unwrap();
    let both = Query::table("tc")
        .filter(col("a").eq(lit(0)))
        .filter(col("b").eq(lit(0)))
        .select(["id"]);
    let text = planned(&pinned, &both);
    assert!(
        text.contains("BitmapScan tc_a in (0) est=95") && text.contains("Filter (b = 0)"),
        "{text}"
    );
    let only_b = Query::table("tc")
        .filter(col("b").eq(lit(0)))
        .select(["id"]);
    assert!(planned(&pinned, &only_b).contains("TableColumnsScan tc"));
}
