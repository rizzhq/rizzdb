//! Correlated subqueries run from their one bound statement (ADR-0074): what a subquery reads
//! under a `WITH` item that reads the outer row is never reused for another outer row, and a
//! subquery in a grouped statement reads grouped columns only.

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::execute_sql;
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn engine() -> Engine {
    let e = Engine::create(Arc::new(SimVfs::new(4423)), EngineConfig::default()).expect("ok");
    for sql in [
        "CREATE TABLE cb_o (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE cb_i (id BIGINT PRIMARY KEY, o BIGINT)",
        "INSERT INTO cb_o VALUES (1, 2), (2, 1), (3, 0)",
        "INSERT INTO cb_i VALUES (10, 1), (11, 1), (20, 2)",
    ] {
        execute_sql(&e, sql).expect("ok");
    }
    e
}

#[test]
fn an_uncorrelated_subquery_over_a_correlated_with_item_runs_per_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, ( \
            WITH c AS (SELECT i.id FROM cb_i i WHERE i.o = o.id) \
            SELECT (SELECT MAX(id) FROM c) \
         ) FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(11)],
            vec![Value::Int64(2), Value::Int64(20)],
            vec![Value::Int64(3), Value::Null],
        ]
    );
}

#[test]
fn limit_and_table_function_arguments_read_the_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, \
            (SELECT COUNT(*) FROM (SELECT i.id FROM cb_i i ORDER BY i.id LIMIT o.n) AS t), \
            (SELECT SUM(g.v) FROM generate_series(1, o.n) AS g(v)) \
         FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(2), Value::Int64(3)],
            vec![Value::Int64(2), Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(0), Value::Null],
        ]
    );
}

#[test]
fn a_subquery_in_a_grouped_statement_reads_grouped_columns_only() {
    let e = engine();
    let err = execute_sql(
        &e,
        "SELECT o.n, (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) FROM cb_o o GROUP BY o.n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("GROUP BY"), "{err}");
    let rows = query_rows(
        &e,
        "SELECT o.id, (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) FROM cb_o o \
         GROUP BY o.id ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(0)],
        ]
    );
}

#[test]
fn a_join_condition_reads_the_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, \
            (SELECT COUNT(*) FROM cb_i a JOIN cb_i b ON a.o = b.o AND a.o = o.id), \
            (SELECT COUNT(b.id) FROM cb_i a LEFT JOIN cb_i b ON b.id = a.id + o.id), \
            (SELECT COUNT(*) FROM cb_i a NATURAL JOIN cb_i b \
                LEFT SEMI JOIN cb_i c ON c.o = o.id AND c.id >= a.id) \
         FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(4),
                Value::Int64(1),
                Value::Int64(2)
            ],
            vec![
                Value::Int64(2),
                Value::Int64(1),
                Value::Int64(0),
                Value::Int64(3)
            ],
            vec![
                Value::Int64(3),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0)
            ],
        ]
    );
}
