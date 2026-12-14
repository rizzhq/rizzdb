//! Correlated subqueries run from their one bound statement (ADR-0074): what a subquery reads
//! under a `WITH` item that reads the outer row is never reused for another outer row, and a
//! subquery in a grouped statement reads grouped columns only. Two subqueries with the same
//! outer values never share cached rows, wherever they sit in an expression.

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

#[test]
fn sibling_subqueries_under_an_operator_keep_their_own_rows() {
    let e = engine();
    let i = Value::Int64;
    assert_eq!(
        query_rows(
            &e,
            "SELECT o.id, (SELECT SUM(id) FROM cb_i i WHERE i.o = o.id) + 0, \
             (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) + 0 FROM cb_o o ORDER BY o.id",
        ),
        vec![
            vec![i(1), i(21), i(2)],
            vec![i(2), i(20), i(1)],
            vec![i(3), Value::Null, i(0)],
        ]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT o.id, (SELECT MAX(id) FROM cb_i i WHERE i.o = o.id) + 0, \
             (SELECT MIN(id) FROM cb_i i WHERE i.o = o.id) + 0 FROM cb_o o \
             WHERE (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) > 0 ORDER BY o.id",
        ),
        vec![vec![i(1), i(11), i(10)], vec![i(2), i(20), i(20)]]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT (SELECT 'a' FROM cb_i i WHERE i.id = o.id + 9) || '', \
             (SELECT 'b' FROM cb_i i WHERE i.id = o.id + 9) || '' FROM cb_o o WHERE o.id = 1",
        ),
        vec![vec![Value::text("a"), Value::text("b")]]
    );
}

/// What a correlated subquery builds while it runs (its output rows, groups, `DISTINCT` keys,
/// a join that reads the outer row) is charged as it is made, so a small pool stops it.
#[test]
fn correlated_subquery_work_is_charged_to_the_pool() {
    let e = Engine::create(Arc::new(SimVfs::new(0x6d1)), EngineConfig::default()).expect("ok");
    execute_sql(&e, "CREATE TABLE cm (id INT PRIMARY KEY, g INT, s TEXT)").expect("ok");
    let values: Vec<String> = (1..=300)
        .map(|i| format!("({i}, {}, 'x{i}')", i % 7))
        .collect();
    execute_sql(&e, &format!("INSERT INTO cm VALUES {}", values.join(", "))).expect("ok");
    for sql in [
        "SELECT a.id FROM cm a WHERE a.id < 3 AND 'zz' IN \
         (SELECT REPEAT(b.s, 2000) FROM cm b WHERE b.g <> a.g)",
        "SELECT a.id FROM cm a WHERE a.id < 3 AND EXISTS \
         (SELECT 1 FROM cm b WHERE b.g <> a.g GROUP BY REPEAT(b.s, 2000) HAVING COUNT(*) > 5)",
        "SELECT a.id FROM cm a WHERE a.id < 3 AND EXISTS \
         (SELECT DISTINCT REPEAT(b.s, 2000) FROM cm b WHERE b.g <> a.g)",
        "SELECT a.id FROM cm a WHERE a.id = 1 AND EXISTS \
         (SELECT 1 FROM cm b JOIN cm c ON c.id > b.id AND a.id > 0 WHERE REPEAT(c.s, 50) = '')",
    ] {
        let pool = rizzdb_query::QueryMemoryPool::new(1024 * 1024);
        let err = pool.run(|| execute_sql(&e, sql)).unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{sql}: {err:?}"
        );
        assert_eq!(pool.used(), 0, "{sql}");
    }
}
