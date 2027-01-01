//! Differential SQL facet tests across bitmap indexes, ordered indexes, nullable columns,
//! own writes, and pinned snapshots on `Reference`, `Lsm`, and `Column` storage layouts.
//!
//! Creates `t(id Int64 PK, a Int64, b Text, c Date, e Int64, g Int64 NULL, h Int64 NULL)` with
//! bitmap indexes on `a`, `b`, `c` (and verifies creating a bitmap index on nullable `g` is
//! rejected) plus ordered indexes on `e`, `(a, e)`, and nullable `h`. Compares planned SQL
//! queries against unindexable scan SQL and an independent three-valued full-scan oracle.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{execute_sql_query, execute_sql_query_with_stats};
use rizzdb_txn::{Engine, EngineConfig, RowStorage, Txn};

fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: matches!(name, "g" | "h"),
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![
            col("id", DataType::Int64),
            col("a", DataType::Int64),
            col("b", DataType::Text),
            col("c", DataType::Date),
            col("e", DataType::Int64),
            col("g", DataType::Int64),
            col("h", DataType::Int64),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

const NAMES: [&str; 7] = ["id", "a", "b", "c", "e", "g", "h"];
const INDEXED: [usize; 3] = [1, 2, 3];

fn value(c: usize, v: i64) -> Value {
    match c {
        2 => Value::text(&format!("x{v}")),
        3 => Value::date_days(i32::try_from(v).unwrap()).unwrap(),
        _ => Value::Int64(v),
    }
}

fn sql_lit(v: &Value) -> String {
    match v {
        Value::Int64(n) => n.to_string(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Date(d) => format!("DATE '{d}'"),
        other => panic!("unexpected literal {other:?}"),
    }
}

fn random_value(rng: &mut ChaCha8Rng, c: usize) -> Value {
    if c >= 5 && rng.random_bool(0.2) {
        Value::Null
    } else {
        value(c, rng.random_range(0..5))
    }
}

fn random_row(rng: &mut ChaCha8Rng, k: i64) -> Row {
    let mut values = vec![Value::Int64(k)];
    for c in 1..=6 {
        values.push(random_value(rng, c));
    }
    Row::new(values)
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
    let (t, _) = e.create_table(table()).unwrap();
    let indexes: Vec<IndexId> = INDEXED
        .into_iter()
        .map(|c| {
            e.create_index(&format!("t_{}", NAMES[c]), t, ColumnId::new(c as u16))
                .unwrap()
                .0
        })
        .collect();
    for i in &indexes {
        assert!(e.wait_for_index(*i, e.visible_ts(), Duration::from_secs(60)));
    }
    assert!(matches!(
        e.create_index("t_g", t, ColumnId::new(5)),
        Err(Error::InvalidSchema { .. })
    ));
    for (name, cols) in [("t_oe", vec![4]), ("t_oae", vec![1, 4]), ("t_oh", vec![6])] {
        let cols = cols.into_iter().map(ColumnId::new).collect();
        match e.create_ordered_index_empty(name, t, cols, false) {
            Ok((i, _)) => assert!(e.begin_read_only().index_readable(i)),
            Err(Error::Unsupported { .. }) => {}
            Err(err) => panic!("{err:?}"),
        }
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
                let c = rng.random_range(1..=6);
                let v = random_value(rng, c);
                tx.update_columns(t, id, &[(ColumnId::new(c as u16), v)])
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

#[derive(Clone, Debug)]
enum Pred {
    Eq(usize, Value),
    In(usize, Vec<Value>),
    Ge(usize, Value),
    Lt(usize, Value),
    NotEq(usize, Value),
    IsNull(usize),
}

impl Pred {
    fn to_sql(&self, force_scan: bool) -> String {
        let col = |c: usize| -> String {
            if !force_scan {
                return NAMES[c].to_owned();
            }
            match c {
                2 => format!("({} || '')", NAMES[c]),
                3 => format!("COALESCE({}, {})", NAMES[c], NAMES[c]),
                _ => format!("({} + 0)", NAMES[c]),
            }
        };
        match self {
            Self::Eq(c, v) => format!("{} = {}", col(*c), sql_lit(v)),
            Self::In(c, vs) => {
                let list = vs.iter().map(sql_lit).collect::<Vec<_>>().join(", ");
                format!("{} IN ({list})", col(*c))
            }
            Self::Ge(c, v) => format!("{} >= {}", col(*c), sql_lit(v)),
            Self::Lt(c, v) => format!("{} < {}", col(*c), sql_lit(v)),
            Self::NotEq(c, v) => format!("NOT ({} = {})", col(*c), sql_lit(v)),
            Self::IsNull(c) => format!("{} IS NULL", NAMES[*c]),
        }
    }

    fn eval(&self, row: &[Value]) -> Option<bool> {
        match self {
            Self::Eq(c, v) => {
                if row[*c] == Value::Null {
                    None
                } else {
                    Some(row[*c] == *v)
                }
            }
            Self::In(c, vs) => {
                if row[*c] == Value::Null {
                    None
                } else {
                    Some(vs.contains(&row[*c]))
                }
            }
            Self::Ge(c, v) => {
                if row[*c] == Value::Null {
                    None
                } else {
                    Some(row[*c] >= *v)
                }
            }
            Self::Lt(c, v) => {
                if row[*c] == Value::Null {
                    None
                } else {
                    Some(row[*c] < *v)
                }
            }
            Self::NotEq(c, v) => {
                if row[*c] == Value::Null {
                    None
                } else {
                    Some(row[*c] != *v)
                }
            }
            Self::IsNull(c) => Some(row[*c] == Value::Null),
        }
    }
}

fn random_preds(rng: &mut ChaCha8Rng) -> Vec<Pred> {
    let mut out = Vec::new();
    for _ in 0..rng.random_range(1..=3) {
        let p = match rng.random_range(0..10) {
            0..=2 => {
                let c = INDEXED[rng.random_range(0..INDEXED.len())];
                Pred::Eq(c, value(c, rng.random_range(0..5)))
            }
            3..=4 => {
                let c = INDEXED[rng.random_range(0..INDEXED.len())];
                Pred::In(
                    c,
                    vec![
                        value(c, rng.random_range(0..5)),
                        value(c, rng.random_range(0..5)),
                    ],
                )
            }
            5 => Pred::Ge(4, Value::Int64(rng.random_range(0..5))), // e ordered
            6 => Pred::Lt(4, Value::Int64(rng.random_range(1..5))),
            7 => Pred::Ge(6, Value::Int64(rng.random_range(0..5))), // nullable h ordered
            8 => Pred::NotEq(6, Value::Int64(rng.random_range(0..5))),
            _ => Pred::IsNull(if rng.random_bool(0.5) { 5 } else { 6 }),
        };
        out.push(p);
    }
    out
}

fn check_tx(tx: &Txn<'_>, t: TableId, rng: &mut ChaCha8Rng, label: &str) {
    let rows: Vec<Vec<Value>> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, row)| row.values().to_vec())
        .collect();
    for q_idx in 0..14 {
        let preds = random_preds(rng);
        let group_slot = [1, 2, 3, 4, 5][rng.random_range(0..5)];
        let group_col = NAMES[group_slot];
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

        let mut expected_total = 0_i64;
        let mut expected_groups: BTreeMap<Value, i64> = BTreeMap::new();
        for row in &rows {
            if preds.iter().all(|p| p.eval(row) == Some(true)) {
                expected_total += 1;
                *expected_groups.entry(row[group_slot].clone()).or_default() += 1;
            }
        }
        let mut expected_rows: Vec<Vec<Value>> = expected_groups
            .into_iter()
            .map(|(k, c)| vec![k, Value::Int64(c)])
            .collect();
        expected_rows.sort();

        let group_sql =
            format!("SELECT {group_col}, COUNT(*) FROM t WHERE {where_idx} GROUP BY {group_col}");
        let scan_sql =
            format!("SELECT {group_col}, COUNT(*) FROM t WHERE {where_scan} GROUP BY {group_col}");
        let mut got_idx = execute_sql_query(tx, &group_sql).unwrap().to_rows();
        let mut got_scan = execute_sql_query(tx, &scan_sql).unwrap().to_rows();
        got_idx.sort();
        got_scan.sort();
        assert_eq!(got_idx, expected_rows, "{label} q{q_idx} idx: {group_sql}");
        assert_eq!(got_scan, expected_rows, "{label} q{q_idx} scan: {scan_sql}");

        let cnt_sql = format!("SELECT COUNT(*) FROM t WHERE {where_idx}");
        let got_cnt = execute_sql_query(tx, &cnt_sql).unwrap().to_rows();
        assert_eq!(
            got_cnt,
            vec![vec![Value::Int64(expected_total)]],
            "{label} q{q_idx} count: {cnt_sql}"
        );
    }
}

fn run_storage(storage: RowStorage, seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (e, t) = engine(storage, seed);
    let mut snaps = Vec::new();
    for step in 0..24 {
        commit_random(&e, t, &mut rng);
        if step % 8 == 0 {
            snaps.push(e.begin_read_only());
        }
        if step % 6 == 5 {
            let ro = e.begin_read_only();
            check_tx(&ro, t, &mut rng, &format!("{storage:?} step {step}"));
        }
    }
    for (idx, snap) in snaps.iter().enumerate() {
        check_tx(snap, t, &mut rng, &format!("{storage:?} snap {idx}"));
    }
    drop(snaps);

    let mut wtx = e.begin();
    for _ in 0..8 {
        let k = rng.random_range(0..45);
        write(&mut wtx, t, &mut rng, k);
    }
    check_tx(&wtx, t, &mut rng, &format!("{storage:?} own writes"));
    drop(wtx);

    let ro = e.begin_read_only();
    let (_, stats) = execute_sql_query_with_stats(
        &ro,
        "SELECT b, COUNT(*) FROM t WHERE a IN (1, 2) GROUP BY b",
    )
    .unwrap();
    assert!(!stats.plan.is_empty());
}

#[test]
fn sql_facet_paths_reference() {
    run_storage(RowStorage::Reference, 7201);
}

#[test]
fn sql_facet_paths_lsm() {
    run_storage(RowStorage::Lsm, 7202);
}

#[test]
fn sql_facet_paths_column() {
    run_storage(RowStorage::Column, 7203);
}
