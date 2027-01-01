//! Differential SQL facet tests over banded and multi-column bitmap indexes.
//!
//! Creates `p(id, a, price, stock, cat, e)` with multi-column bitmap indexes
//! `f = [a, price BANDS(20, 50, 80), stock BANDS(1)]`, `g = [e, cat]`, `cat_i = [cat]`, and
//! `price_i = [price]`. Exercises randomized mutations, own uncommitted writes, and pinned
//! snapshots across `Reference`, `Lsm`, and `Column` storage layouts, asserting exact parity
//! between planned SQL queries (`GROUP BY`, `COUNT(*)`, `COUNT(*) FILTER (WHERE ...)`, banded
//! range predicates) and an independent full-scan oracle.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{execute_sql_query, execute_sql_query_with_stats};
use rizzdb_txn::{Engine, EngineConfig, RowStorage, Txn};

/// `p(id, a, price, stock, cat, e)`, all `Int64`, NOT NULL.
const NAMES: [&str; 6] = ["id", "a", "price", "stock", "cat", "e"];
/// Value domains `0..n` per slot (`id` unused).
const DOMAIN: [i64; 6] = [0, 4, 100, 20, 5, 6];
const PRICE_BOUNDS: [i64; 3] = [20, 50, 80];
const STOCK_BOUNDS: [i64; 1] = [1];

fn bounds(name: &str) -> Option<&'static [i64]> {
    match name {
        "price" => Some(&PRICE_BOUNDS),
        "stock" => Some(&STOCK_BOUNDS),
        _ => None,
    }
}

fn slot(name: &str) -> usize {
    NAMES.iter().position(|n| *n == name).unwrap()
}

fn column(name: &str) -> ColumnId {
    ColumnId::new(u16::try_from(slot(name)).unwrap())
}

fn banded(name: &str) -> BitmapColumn {
    BitmapColumn {
        column: column(name),
        bands: Some(
            Bands::new(
                DataType::Int64,
                bounds(name)
                    .unwrap()
                    .iter()
                    .map(|v| Value::Int64(*v))
                    .collect(),
            )
            .unwrap(),
        ),
    }
}

fn plain(name: &str) -> BitmapColumn {
    BitmapColumn::plain(column(name))
}

fn engine(storage: RowStorage, seed: u64) -> (Engine, TableId) {
    let e = Engine::create(
        Arc::new(SimVfs::new(seed)),
        EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("p"),
            columns: NAMES
                .iter()
                .map(|n| ColumnDef {
                    name: (*n).to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let indexes: Vec<IndexId> = [
        ("f", vec![plain("a"), banded("price"), banded("stock")]),
        ("g", vec![plain("e"), plain("cat")]),
        ("cat_i", vec![plain("cat")]),
        ("price_i", vec![plain("price")]),
    ]
    .into_iter()
    .map(|(name, positions)| e.create_bitmap_index(name, t, &positions).unwrap().0)
    .collect();
    for i in indexes {
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(60)));
    }
    (e, t)
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    values.extend(
        DOMAIN[1..]
            .iter()
            .map(|n| Value::Int64(rng.random_range(0..*n))),
    );
    Row::new(values)
}

fn write(tx: &mut Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, k: i64) {
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        None => {
            tx.insert(t, random_row(rng, k)).unwrap();
        }
        Some((id, _)) => match rng.random_range(0..6) {
            0 => tx.delete(t, id).unwrap(),
            1 => tx.update(t, id, random_row(rng, k)).unwrap(),
            _ => {
                let c = rng.random_range(1..NAMES.len());
                let v = Value::Int64(rng.random_range(0..DOMAIN[c]));
                tx.update_columns(t, id, &[(ColumnId::new(u16::try_from(c).unwrap()), v)])
                    .unwrap();
            }
        },
    }
}

fn commit_random(e: &Engine, t: TableId, rng: &mut ChaCha8Rng) {
    let mut tx = e.begin();
    for _ in 0..rng.random_range(1..=4) {
        let k = rng.random_range(0..50);
        write(&mut tx, t, rng, k);
    }
    tx.commit().unwrap();
}

#[derive(Clone, Debug)]
enum Pred {
    Eq(usize, i64),
    In(usize, Vec<i64>),
    Ge(usize, i64),
    Lt(usize, i64),
    Range(usize, i64, i64),
}

impl Pred {
    fn to_sql(&self, force_scan: bool) -> String {
        let col = |c: usize| {
            if force_scan {
                format!("({} + 0)", NAMES[c])
            } else {
                NAMES[c].to_owned()
            }
        };
        match self {
            Self::Eq(c, v) => format!("{} = {v}", col(*c)),
            Self::In(c, vs) => {
                let list = vs.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
                format!("{} IN ({list})", col(*c))
            }
            Self::Ge(c, v) => format!("{} >= {v}", col(*c)),
            Self::Lt(c, v) => format!("{} < {v}", col(*c)),
            Self::Range(c, lo, hi) => format!("({} >= {lo} AND {} < {hi})", col(*c), col(*c)),
        }
    }

    fn eval(&self, row: &[Value]) -> bool {
        let val = |c: usize| match row[c] {
            Value::Int64(n) => n,
            ref other => panic!("expected Int64, got {other:?}"),
        };
        match self {
            Self::Eq(c, v) => val(*c) == *v,
            Self::In(c, vs) => vs.contains(&val(*c)),
            Self::Ge(c, v) => val(*c) >= *v,
            Self::Lt(c, v) => val(*c) < *v,
            Self::Range(c, lo, hi) => {
                let x = val(*c);
                x >= *lo && x < *hi
            }
        }
    }
}

fn random_preds(rng: &mut ChaCha8Rng) -> Vec<Pred> {
    let mut preds = Vec::new();
    for _ in 0..rng.random_range(1..=3) {
        let p = match rng.random_range(0..7) {
            0 => Pred::Eq(1, rng.random_range(0..DOMAIN[1])), // a
            1 => Pred::Eq(4, rng.random_range(0..DOMAIN[4])), // cat
            2 => Pred::In(
                4,
                vec![
                    rng.random_range(0..DOMAIN[4]),
                    rng.random_range(0..DOMAIN[4]),
                ],
            ),
            3 => Pred::Ge(3, 1), // stock banded [1]
            4 => Pred::Lt(3, 1), // stock banded [1]
            5 => {
                // price band or interior/edge range
                let bounds = [0, 20, 50, 80, 100];
                let lo = bounds[rng.random_range(0..4)];
                let hi = bounds[rng.random_range(1..5)].max(lo + 10);
                Pred::Range(2, lo, hi)
            }
            _ => Pred::Ge(5, rng.random_range(0..DOMAIN[5])), // e
        };
        preds.push(p);
    }
    preds
}

fn scan_rows(tx: &Txn<'_>, t: TableId) -> Vec<Vec<Value>> {
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, row)| row.values().to_vec())
        .collect()
}

fn check_tx(tx: &Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, label: &str) {
    let rows = scan_rows(tx, t);
    for q_idx in 0..12 {
        let preds = random_preds(rng);
        let group_col = ["a", "cat", "e"][rng.random_range(0..3)];
        let group_slot = slot(group_col);
        let where_idx = preds
            .iter()
            .map(|p| p.to_sql(false))
            .collect::<Vec<_>>()
            .join(" AND ");
        let where_scan = preds
            .iter()
            .map(|p| p.to_sql(true))
            .collect::<Vec<_>>()
            .join(" AND ");

        // Oracle counts.
        let mut expected_total = 0_i64;
        let mut expected_groups: BTreeMap<i64, i64> = BTreeMap::new();
        let mut expected_bands = [0_i64; 4];
        for row in &rows {
            if preds.iter().all(|p| p.eval(row)) {
                expected_total += 1;
                let Value::Int64(gv) = row[group_slot] else {
                    unreachable!()
                };
                *expected_groups.entry(gv).or_default() += 1;
                let Value::Int64(pr) = row[2] else {
                    unreachable!()
                };
                let b = if pr < 20 {
                    0
                } else if pr < 50 {
                    1
                } else if pr < 80 {
                    2
                } else {
                    3
                };
                expected_bands[b] += 1;
            }
        }
        let expected_group_rows: Vec<Vec<Value>> = expected_groups
            .into_iter()
            .map(|(k, c)| vec![Value::Int64(k), Value::Int64(c)])
            .collect();

        // 1. GROUP BY facet query (indexed vs unindexable scan vs oracle).
        let group_sql = format!(
            "SELECT {group_col}, COUNT(*) FROM p WHERE {where_idx} GROUP BY {group_col} ORDER BY {group_col} ASC"
        );
        let group_scan_sql = format!(
            "SELECT {group_col}, COUNT(*) FROM p WHERE {where_scan} GROUP BY {group_col} ORDER BY {group_col} ASC"
        );
        let got_idx = execute_sql_query(tx, &group_sql).unwrap().to_rows();
        let got_scan = execute_sql_query(tx, &group_scan_sql).unwrap().to_rows();
        assert_eq!(got_idx, expected_group_rows, "{label} q{q_idx} group idx");
        assert_eq!(got_scan, expected_group_rows, "{label} q{q_idx} group scan");

        // 2. Conditional banded counts (`COUNT(*) FILTER (WHERE ...)`).
        let cond_sql = format!(
            "SELECT COUNT(*), \
             COUNT(*) FILTER (WHERE price < 20), \
             COUNT(*) FILTER (WHERE price >= 20 AND price < 50), \
             COUNT(*) FILTER (WHERE price >= 50 AND price < 80), \
             COUNT(*) FILTER (WHERE price >= 80) \
             FROM p WHERE {where_idx}"
        );
        let got_cond = execute_sql_query(tx, &cond_sql).unwrap().to_rows();
        assert_eq!(
            got_cond,
            vec![vec![
                Value::Int64(expected_total),
                Value::Int64(expected_bands[0]),
                Value::Int64(expected_bands[1]),
                Value::Int64(expected_bands[2]),
                Value::Int64(expected_bands[3]),
            ]],
            "{label} q{q_idx} cond agg"
        );
    }
}

fn run_storage(storage: RowStorage, seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (e, t) = engine(storage, seed);
    let mut snapshots = Vec::new();
    for step in 0..20 {
        commit_random(&e, t, &mut rng);
        if step % 6 == 0 {
            snapshots.push(e.begin_read_only());
        }
        if step % 5 == 4 {
            let ro = e.begin_read_only();
            check_tx(&ro, t, &mut rng, &format!("{storage:?} step {step}"));
        }
    }
    // Check pinned historical snapshots.
    for (idx, snap) in snapshots.iter().enumerate() {
        check_tx(snap, t, &mut rng, &format!("{storage:?} snap {idx}"));
    }
    drop(snapshots);
    // Check uncommitted read-your-writes transaction.
    let mut wtx = e.begin();
    for _ in 0..8 {
        let k = rng.random_range(0..55);
        write(&mut wtx, t, &mut rng, k);
    }
    check_tx(&wtx, t, &mut rng, &format!("{storage:?} own writes"));
    drop(wtx);

    // Verify EXPLAIN plans banded range predicates cleanly.
    let ro = e.begin_read_only();
    let (_, stats) = execute_sql_query_with_stats(
        &ro,
        "SELECT COUNT(*) FROM p WHERE stock >= 1 AND price >= 20 AND price < 80",
    )
    .unwrap();
    assert!(!stats.plan.is_empty());
}

#[test]
fn sql_banded_facets_reference() {
    run_storage(RowStorage::Reference, 7101);
}

#[test]
fn sql_banded_facets_lsm() {
    run_storage(RowStorage::Lsm, 7102);
}

#[test]
fn sql_banded_facets_column() {
    run_storage(RowStorage::Column, 7103);
}
