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
use nexdb_query::{execute, execute_traced, explain};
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
        "Project [id]\n  BitmapScan t_a in (1, 2) ∧ t_b in ('x1')\n"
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
        "Project [id]\n  Filter (((e = 2) AND (a < 3)) AND ((b = 'x1') OR (c = date'1970-01-02')))\n    BitmapScan t_a in (1)\n"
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
        "Project [id]\n  BitmapScan t_c in (date'1970-01-03') ∧ t_d in (decimal'0.25', decimal'0.75')\n"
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
