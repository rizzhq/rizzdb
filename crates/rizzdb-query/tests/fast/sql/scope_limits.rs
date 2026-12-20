//! Statement limits and scoping rules shared by execution and statement description: the
//! per-`SELECT` join count, `RETURNING` wildcard width, `NATURAL JOIN` right-hand column
//! visibility, the static type of a scalar subquery that yields no row or NULL, and long
//! conjunctions, which every pass keeps balanced.

use std::sync::Arc;

use rizzdb_core::{DataType, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn engine() -> Engine {
    Engine::create(Arc::new(SimVfs::new(4421)), EngineConfig::default()).expect("ok")
}

fn joins_sql(n: usize, kind: &str) -> String {
    let mut sql = "SELECT a.id FROM a".to_owned();
    for i in 0..n {
        sql.push_str(&format!(" {kind} a j{i} ON j{i}.id = a.id"));
    }
    sql
}

#[test]
fn a_select_joins_at_most_max_joins_tables() {
    let e = engine();
    execute_sql(&e, "CREATE TABLE a (id INT PRIMARY KEY)").expect("ok");
    execute_sql(&e, "INSERT INTO a VALUES (1), (2)").expect("ok");
    let max = rizzdb_sql::limits::MAX_JOINS;
    assert_eq!(query_rows(&e, &joins_sql(max, "JOIN")).len(), 2);
    for kind in ["JOIN", "LEFT JOIN", "LEFT SEMI JOIN", "LEFT ANTI JOIN"] {
        let err = execute_sql(&e, &joins_sql(max + 1, kind)).unwrap_err();
        assert!(
            err.to_string().contains("maximum join count"),
            "{kind}: {err}"
        );
    }
    // A chain far past the limit fails at parse time, before any recursive walk or drop.
    let err = execute_sql(&e, &joins_sql(10_000, "LEFT SEMI JOIN")).unwrap_err();
    assert!(err.to_string().contains("maximum join count"), "{err}");
}

#[test]
fn returning_wildcards_are_bounded_by_max_columns() {
    let e = engine();
    let cols: Vec<String> = (0..40).map(|i| format!("c{i} INT")).collect();
    execute_sql(
        &e,
        &format!(
            "CREATE TABLE wide (id INT PRIMARY KEY, {})",
            cols.join(", ")
        ),
    )
    .expect("ok");
    let ok = prepare_sql("DELETE FROM wide RETURNING *, *").expect("ok");
    let ro = e.begin_read_only();
    assert_eq!(ok.describe(&ro).expect("ok").columns.expect("ok").len(), 82);
    let stars = vec!["*"; 41].join(", ");
    let sql = format!("DELETE FROM wide RETURNING {stars}");
    let wide = prepare_sql(&sql).expect("ok");
    let err = wide.describe(&ro).unwrap_err();
    assert!(
        err.to_string().contains("maximum column limit"),
        "describe: {err}"
    );
    drop(ro);
    let err = execute_sql(&e, &sql).unwrap_err();
    assert!(
        err.to_string().contains("maximum column limit"),
        "execute: {err}"
    );
}

#[test]
fn natural_join_keeps_qualified_right_columns() {
    let e = engine();
    execute_sql(&e, "CREATE TABLE l (id BIGINT PRIMARY KEY, x BIGINT)").expect("ok");
    execute_sql(&e, "CREATE TABLE r (id BIGINT PRIMARY KEY, y BIGINT)").expect("ok");
    execute_sql(&e, "INSERT INTO l VALUES (1, 10), (2, 20)").expect("ok");
    execute_sql(&e, "INSERT INTO r VALUES (1, 100), (3, 300)").expect("ok");
    // `*` lists the common column once; `r.id` and `r.*` still name the right-hand side.
    let ro = e.begin_read_only();
    for (sql, rows, cols) in [
        (
            "SELECT * FROM l NATURAL JOIN r",
            vec![vec![1, 10, 100]],
            vec!["id", "x", "y"],
        ),
        (
            "SELECT r.id, l.id FROM l NATURAL JOIN r",
            vec![vec![1, 1]],
            vec!["id", "id"],
        ),
        (
            "SELECT r.* FROM l NATURAL JOIN r",
            vec![vec![1, 100]],
            vec!["id", "y"],
        ),
        (
            "SELECT id, y FROM l NATURAL JOIN r",
            vec![vec![1, 100]],
            vec!["id", "y"],
        ),
        (
            "SELECT r.id, count(*) AS n FROM l NATURAL JOIN r GROUP BY r.id",
            vec![vec![1, 1]],
            vec!["id", "n"],
        ),
        (
            "SELECT count(*) AS n FROM l NATURAL JOIN r WHERE r.id = 1 AND r.y > 0",
            vec![vec![1]],
            vec!["n"],
        ),
        // The row-at-a-time path (a correlated subquery in the projection).
        (
            "SELECT r.id, (SELECT count(*) FROM l l2 WHERE l2.id = r.id) AS n \
             FROM l NATURAL JOIN r",
            vec![vec![1, 1]],
            vec!["id", "n"],
        ),
        (
            "SELECT r.*, (SELECT max(l2.x) FROM l l2 WHERE l2.id <= r.id) AS m \
             FROM l NATURAL JOIN r",
            vec![vec![1, 100, 10]],
            vec!["id", "y", "m"],
        ),
    ] {
        let want: Vec<Vec<Value>> = rows
            .into_iter()
            .map(|r| r.into_iter().map(Value::Int64).collect())
            .collect();
        assert_eq!(query_rows(&e, sql), want, "{sql}");
        let described: Vec<String> = prepare_sql(sql)
            .expect("ok")
            .describe(&ro)
            .expect("ok")
            .columns
            .expect("ok")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(described, cols, "{sql}");
    }
}

#[test]
fn an_empty_or_null_scalar_subquery_keeps_its_static_type() {
    let e = engine();
    execute_sql(
        &e,
        "CREATE TABLE f (id INT PRIMARY KEY, v DOUBLE PRECISION)",
    )
    .expect("ok");
    execute_sql(&e, "CREATE TABLE a (id INT PRIMARY KEY, x INT)").expect("ok");
    execute_sql(&e, "INSERT INTO f VALUES (1, NULL), (2, 3.0)").expect("ok");
    execute_sql(&e, "INSERT INTO a VALUES (1, 3), (2, NULL)").expect("ok");
    for (sql, want) in [
        // No row: the subquery is a NULL of type double precision, so COALESCE is a double.
        (
            "SELECT COALESCE((SELECT v FROM f WHERE id = 99), 1) / 2",
            vec![vec![Value::float(0.5)]],
        ),
        // A NULL value: the same.
        (
            "SELECT COALESCE((SELECT v FROM f WHERE id = 1), 1) / 2",
            vec![vec![Value::float(0.5)]],
        ),
        (
            "SELECT CASE WHEN true THEN (SELECT v FROM f WHERE id = 99) ELSE 1 END",
            vec![vec![Value::Null]],
        ),
        // Correlated: the column is an integer, the subquery a double.
        (
            "SELECT COALESCE(a.x, (SELECT f.v FROM f WHERE f.id = a.id)) / 2 FROM a ORDER BY a.id",
            vec![vec![Value::float(1.5)], vec![Value::float(1.5)]],
        ),
    ] {
        assert_eq!(query_rows(&e, sql), want, "{sql}");
    }
    let ro = e.begin_read_only();
    let d = prepare_sql("SELECT COALESCE((SELECT v FROM f WHERE id = 99), 1) / 2")
        .expect("ok")
        .describe(&ro)
        .expect("ok");
    assert_eq!(d.columns.expect("ok")[0].1, DataType::Float64);
}

/// A `WHERE` of thousands of conjuncts runs on every path that splits and recombines them
/// (table scan, key lookup, join, aggregate) without a tree as deep as the list is long.
#[test]
fn long_conjunctions_stay_balanced_on_every_path() {
    let e = engine();
    execute_sql(&e, "CREATE TABLE t (id INT PRIMARY KEY, a INT)").expect("ok");
    execute_sql(&e, "CREATE TABLE u (id INT PRIMARY KEY)").expect("ok");
    execute_sql(&e, "INSERT INTO t VALUES (1, 1), (2, 2)").expect("ok");
    execute_sql(&e, "INSERT INTO u VALUES (1), (2)").expect("ok");
    let chain = |col: &str| {
        (10..6010)
            .map(|i| format!("{col} <> {i}"))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    for sql in [
        format!("SELECT 1 FROM t WHERE {}", chain("id")),
        format!("SELECT id FROM t WHERE {}", chain("a")),
        format!("SELECT id FROM t WHERE id = 1 AND {}", chain("a")),
        format!("SELECT count(*), sum(a) FROM t WHERE {}", chain("a")),
        format!(
            "SELECT t.id FROM t JOIN u ON u.id = t.id WHERE {}",
            chain("t.a")
        ),
        format!(
            "SELECT id FROM (SELECT id, a FROM t) d WHERE {}",
            chain("a")
        ),
    ] {
        assert!(!query_rows(&e, &sql).is_empty(), "{}", &sql[..60]);
    }
}
