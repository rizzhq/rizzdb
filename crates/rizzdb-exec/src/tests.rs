//! The engine's entry over a real engine: plans, access paths and results.

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_sql::ir::EmptyCatalog;
use rizzdb_txn::{Engine, EngineConfig, Txn};

use super::*;

struct Cat<'a>(&'a Txn<'a>);

impl rizzdb_sql::CatalogLookup for Cat<'_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        self.0.table(name)
    }
    fn table_def(&self, table: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        self.0.table_def(table)
    }
}

/// An engine with `t(k INT64 PRIMARY KEY, v TEXT, n INT64 NULL)` holding `k` in `0..10`,
/// `v = "v{k % 3}"` and `n = k`, `NULL` for even `k`.
fn engine() -> Engine {
    let e = Engine::create(
        Arc::new(rizzdb_log::SimVfs::new(7)),
        EngineConfig::default(),
    )
    .unwrap();
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![
                col("k", DataType::Int64, false),
                col("v", DataType::Text, false),
                col("n", DataType::Int64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut txn = e.begin();
    for k in 0..10 {
        let n = if k % 2 == 0 {
            Value::Null
        } else {
            Value::Int64(k)
        };
        txn.insert(
            t,
            Row::new(vec![
                Value::Int64(k),
                Value::text(&format!("v{}", k % 3)),
                n,
            ]),
        )
        .unwrap();
    }
    txn.commit().unwrap();
    e
}

fn run(e: &Engine, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
    let txn = e.begin_read_only();
    let hints: Vec<Option<DataType>> = params.iter().map(|_| None).collect();
    let bound = rizzdb_sql::bind(&rizzdb_sql::parse(sql)?, &Cat(&txn), &hints)?;
    let p = prepare(&bound)?.expect("covered");
    let ctx = QueryCtx::new(usize::MAX, 0);
    Ok(p.execute_all(params, &ctx, &txn)?.to_rows())
}

fn ints(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Int64(x) => x,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_row_of_constants_and_parameters() {
    let e = engine();
    let rows = run(&e, "SELECT 1, 'a', NULL, $1 + 1", &[Value::Int64(7)]).unwrap();
    assert_eq!(
        rows,
        vec![vec![
            Value::Int64(1),
            Value::text("a"),
            Value::Null,
            Value::Int64(8)
        ]]
    );
    assert!(run(&e, "SELECT 1 WHERE false", &[]).unwrap().is_empty());
}

#[test]
fn filter_sort_distinct_limit_and_offset() {
    let e = engine();
    let rows = run(&e, "SELECT k FROM t WHERE n IS NULL ORDER BY k DESC", &[]).unwrap();
    assert_eq!(ints(&rows), vec![8, 6, 4, 2, 0]);
    let rows = run(&e, "SELECT DISTINCT v FROM t ORDER BY v", &[]).unwrap();
    assert_eq!(rows.len(), 3);
    let rows = run(
        &e,
        "SELECT k FROM t ORDER BY k LIMIT 3 OFFSET $1",
        &[Value::Int64(2)],
    );
    assert_eq!(ints(&rows.unwrap()), vec![2, 3, 4]);
    let rows = run(&e, "SELECT k FROM t ORDER BY n NULLS FIRST, k LIMIT 2", &[]).unwrap();
    assert_eq!(ints(&rows), vec![0, 2]);
    assert!(run(&e, "SELECT k FROM t LIMIT -1", &[]).is_err());
}

#[test]
fn primary_key_points_and_ranges() {
    let e = engine();
    assert_eq!(
        ints(&run(&e, "SELECT k FROM t WHERE k = 4", &[]).unwrap()),
        vec![4]
    );
    let rows = run(&e, "SELECT k, v FROM t WHERE k = $1", &[Value::Int64(5)]).unwrap();
    assert_eq!(rows, vec![vec![Value::Int64(5), Value::text("v2")]]);
    assert!(
        run(&e, "SELECT k FROM t WHERE k = NULL", &[])
            .unwrap()
            .is_empty()
    );
    let rows = run(&e, "SELECT k FROM t WHERE k >= 3 AND k < 6 ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&rows), vec![3, 4, 5]);
    let rows = run(&e, "SELECT k FROM t WHERE 7 < k ORDER BY k", &[]).unwrap();
    assert_eq!(ints(&rows), vec![8, 9]);
}

#[test]
fn uncovered_shapes_prepare_to_none() {
    let e = engine();
    let txn = e.begin_read_only();
    let bind =
        |sql: &str| rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &Cat(&txn), &[]).unwrap();
    assert!(prepare(&bind("SELECT 1 UNION SELECT 2")).unwrap().is_none());
    assert!(prepare(&bind("SELECT count(*) FROM t")).unwrap().is_none());
    assert!(
        prepare(&bind("SELECT a.k FROM t a JOIN t b ON a.k = b.k"))
            .unwrap()
            .is_none()
    );
    let begin = rizzdb_sql::bind(&rizzdb_sql::parse("BEGIN").unwrap(), &EmptyCatalog, &[]);
    assert!(prepare(&begin.unwrap()).unwrap().is_none());
}

#[test]
fn early_stop_and_memory_limit() {
    let e = engine();
    let txn = e.begin_read_only();
    let bound = rizzdb_sql::bind(
        &rizzdb_sql::parse("SELECT k, v FROM t ORDER BY v").unwrap(),
        &Cat(&txn),
        &[],
    )
    .unwrap();
    let p = prepare(&bound).unwrap().unwrap();
    let ctx = QueryCtx::new(64, 0);
    assert!(matches!(
        p.execute_all(&[], &ctx, &txn),
        Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(ctx.used(), 0);
    let ctx = QueryCtx::new(usize::MAX, 0);
    ctx.cancel();
    assert!(p.execute_all(&[], &ctx, &txn).is_err());
}
