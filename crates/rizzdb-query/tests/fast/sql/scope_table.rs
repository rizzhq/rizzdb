//! The FROM clause's scoping rules (docs/internals/sql-and-types.md) as one table: each query runs, its statement
//! description names and types the columns the execution returns, and a `LEFT SEMI` / `LEFT
//! ANTI` join (no PostgreSQL syntax, so outside `tests/pg_regress/scoping.sql`) returns what its
//! `EXISTS` / `NOT EXISTS` form returns.

use std::sync::Arc;

use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn engine() -> Engine {
    let e = Engine::create(Arc::new(SimVfs::new(4422)), EngineConfig::default()).expect("ok");
    for sql in [
        "CREATE TABLE sc_l (id BIGINT PRIMARY KEY, k BIGINT, a TEXT)",
        "CREATE TABLE sc_r (id BIGINT PRIMARY KEY, k BIGINT, b TEXT)",
        "INSERT INTO sc_l VALUES (1, 1, 'l1'), (2, 2, 'l2'), (3, 2, 'l3'), (4, NULL, 'l4')",
        "INSERT INTO sc_r VALUES (1, 1, 'r1'), (2, 2, 'r2'), (3, 3, 'r3'), (5, 2, 'r5')",
    ] {
        execute_sql(&e, sql).expect("ok");
    }
    e
}

/// One query per scoping rule.
const RULES: &[&str] = &[
    // NATURAL: common columns once; the right one reachable qualified and through `t.*`.
    "SELECT * FROM sc_l NATURAL JOIN sc_r ORDER BY id",
    "SELECT sc_r.id, sc_r.k, b FROM sc_l NATURAL JOIN sc_r ORDER BY 1",
    "SELECT sc_r.* FROM sc_l NATURAL JOIN sc_r ORDER BY 1",
    "SELECT * FROM sc_l NATURAL LEFT JOIN sc_r ORDER BY id",
    // JOIN ON sees both sides; `t.*` one side.
    "SELECT l.*, r.b FROM sc_l l LEFT JOIN sc_r r ON l.id = r.id ORDER BY l.id",
    // SEMI / ANTI: the right side is visible to ON only.
    "SELECT * FROM sc_l l LEFT SEMI JOIN sc_r r ON r.k = l.k ORDER BY id",
    "SELECT l.id, a FROM sc_l l LEFT ANTI JOIN sc_r r ON r.id = l.id ORDER BY 1",
    // Derived tables and CTEs.
    "SELECT d.x, d.y FROM (SELECT id, k FROM sc_l) AS d(x, y) WHERE d.y >= 2 ORDER BY d.x",
    "SELECT * FROM (SELECT id AS i, a FROM sc_l WHERE id < 3) d ORDER BY i",
    "WITH c1 AS (SELECT id, k FROM sc_l), c2 AS (SELECT id, k * 10 AS k10 FROM c1) \
     SELECT * FROM c2 ORDER BY id",
    "WITH sc_r AS (SELECT 100 AS id, 1 AS k, 'cte' AS b) SELECT * FROM sc_r",
    // Subqueries: inner names first.
    "SELECT id, (SELECT count(*) FROM sc_r WHERE sc_r.k = sc_l.k) AS c FROM sc_l ORDER BY id",
    "SELECT id FROM sc_l WHERE k IN (SELECT k FROM sc_r WHERE id > 2) ORDER BY id",
    "SELECT COALESCE((SELECT k FROM sc_r WHERE id = 99), 0) AS z",
    // UNION: an untyped NULL takes the peer branch's type.
    "SELECT id, NULL AS x FROM sc_l WHERE id = 1 UNION ALL SELECT id, a FROM sc_l WHERE id = 2",
    "SELECT id, a FROM sc_l WHERE id = 1 UNION SELECT id, NULL FROM sc_l WHERE id = 2 ORDER BY 1",
    "SELECT * FROM sc_l WHERE id = 1 UNION ALL SELECT id, NULL, NULL FROM sc_r ORDER BY 1",
    // A table function's column is named by the item's alias.
    "SELECT s, s * 2 AS d FROM generate_series(1, 3) s ORDER BY s",
];

#[test]
fn every_scoping_rule_is_described_as_it_executes() {
    let e = engine();
    for sql in RULES {
        let SqlResult::Query(rs) =
            execute_sql(&e, sql).unwrap_or_else(|err| panic!("{sql}: {err}"))
        else {
            panic!("{sql}: not a query");
        };
        let ro = e.begin_read_only();
        let described = prepare_sql(sql)
            .and_then(|p| p.describe(&ro))
            .unwrap_or_else(|err| panic!("describe {sql}: {err}"))
            .columns
            .unwrap_or_else(|| panic!("{sql}: no columns described"));
        assert_eq!(described, rs.columns(), "{sql}");
    }
}

/// `RETURNING` lists, described before the statement runs (it writes).
const RETURNING: &[&str] = &[
    "INSERT INTO sc_l VALUES (10, 7, 'n') RETURNING *",
    "INSERT INTO sc_l VALUES (11, 7, 'n') RETURNING sc_l.*, id * 2, a AS label",
    "UPDATE sc_l SET k = k + 1 WHERE id = 1 RETURNING id, k::TEXT, NULL AS gone",
    "DELETE FROM sc_l WHERE id = 2 RETURNING a, (id + k) * 1.5 AS n, upper(a)",
];

#[test]
fn returning_is_described_as_it_executes() {
    let e = engine();
    for sql in RETURNING {
        let described = {
            let ro = e.begin_read_only();
            prepare_sql(sql)
                .and_then(|p| p.describe(&ro))
                .unwrap_or_else(|err| panic!("describe {sql}: {err}"))
                .columns
                .unwrap_or_else(|| panic!("{sql}: no columns described"))
        };
        let SqlResult::Query(rs) =
            execute_sql(&e, sql).unwrap_or_else(|err| panic!("{sql}: {err}"))
        else {
            panic!("{sql}: no RETURNING rows");
        };
        assert_eq!(described, rs.columns(), "{sql}");
    }
}

#[test]
fn semi_and_anti_joins_match_their_exists_forms() {
    let e = engine();
    for (join, exists) in [
        (
            "SELECT * FROM sc_l l LEFT SEMI JOIN sc_r r ON r.k = l.k ORDER BY id",
            "SELECT * FROM sc_l l WHERE EXISTS (SELECT 1 FROM sc_r r WHERE r.k = l.k) ORDER BY id",
        ),
        (
            "SELECT l.id FROM sc_l l LEFT ANTI JOIN sc_r r ON r.k = l.k ORDER BY 1",
            "SELECT l.id FROM sc_l l WHERE NOT EXISTS (SELECT 1 FROM sc_r r WHERE r.k = l.k) \
             ORDER BY 1",
        ),
        (
            "SELECT a FROM sc_l l LEFT SEMI JOIN sc_r r ON r.id = l.id AND b <> 'r2' ORDER BY a",
            "SELECT a FROM sc_l l WHERE EXISTS (SELECT 1 FROM sc_r r WHERE r.id = l.id \
             AND b <> 'r2') ORDER BY a",
        ),
    ] {
        assert_eq!(query_rows(&e, join), query_rows(&e, exists), "{join}");
    }
    // After the join, the right side is out of scope.
    for sql in [
        "SELECT r.b FROM sc_l l LEFT SEMI JOIN sc_r r ON r.id = l.id",
        "SELECT b FROM sc_l l LEFT ANTI JOIN sc_r r ON r.id = l.id",
        "SELECT l.id FROM sc_l l LEFT SEMI JOIN sc_r r ON r.id = l.id WHERE r.k = 1",
    ] {
        assert!(execute_sql(&e, sql).is_err(), "{sql}");
    }
}

#[test]
fn natural_join_rejects_an_ambiguous_common_column() {
    let e = engine();
    let sql = "SELECT * FROM sc_l a JOIN sc_l b ON a.id = b.id NATURAL JOIN sc_r";
    let err = execute_sql(&e, sql).unwrap_err().to_string();
    assert!(err.contains("ambiguous"), "{err}");
}

#[test]
fn order_by_a_name_of_two_outputs_needs_them_equal() {
    let e = engine();
    // Two different columns named `k`: the name is ambiguous, on a table as on a derived one.
    for sql in [
        "SELECT id AS k, k FROM sc_l ORDER BY k",
        "SELECT id AS k, k FROM (SELECT id, k FROM sc_l) s ORDER BY k",
        "SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM sc_l ORDER BY id",
    ] {
        let err = execute_sql(&e, sql).unwrap_err().to_string();
        assert!(err.contains("ambiguous ORDER BY column"), "{sql}: {err}");
    }
    // The same column twice is one sort key.
    assert_eq!(
        query_rows(
            &e,
            "SELECT k, k FROM sc_l WHERE k IS NOT NULL ORDER BY k DESC LIMIT 1"
        ),
        vec![vec![
            rizzdb_core::Value::Int64(2),
            rizzdb_core::Value::Int64(2)
        ]]
    );
}

#[test]
fn default_output_column_names_follow_postgresql_figure_colname() {
    let e = engine();
    let cols = |sql: &str| -> Vec<String> {
        let rizzdb_query::SqlResult::Query(rs) = execute_sql(&e, sql).unwrap() else {
            panic!("expected query result for {sql}");
        };
        rs.columns().iter().map(|(n, _)| n.clone()).collect()
    };

    // CASE: strong name from ELSE only, otherwise "case"; strength precedence with CAST.
    assert_eq!(
        cols(
            "SELECT CASE WHEN id = 1 THEN 10 ELSE id END, \
                    CASE WHEN id = 1 THEN id ELSE 10 END, \
                    CASE WHEN id = 1 THEN id END, \
                    CASE WHEN id = 1 THEN 10 ELSE CASE WHEN id = 2 THEN 20 ELSE k END END, \
                    CAST(CASE WHEN id = 1 THEN 1 ELSE 2 END AS TEXT), \
                    CASE WHEN id = 1 THEN 1 ELSE CAST(1 AS INT) END, \
                    CAST(CASE WHEN id = 1 THEN 1 ELSE id END AS TEXT), \
                    CASE WHEN id = 1 THEN 'a' ELSE CAST(id AS TEXT) END \
             FROM sc_l"
        ),
        ["id", "case", "case", "k", "text", "case", "id", "id"]
    );

    // CAST over columns vs literals, functions, operators, aggregates, subqueries, arrays.
    assert_eq!(
        cols(
            "SELECT CAST(id AS TEXT), CAST(1 AS SMALLINT), CAST(1 AS INT), CAST(1 AS BIGINT), \
                    CAST(1 AS DOUBLE PRECISION), CAST(true AS BOOLEAN), CAST(1 AS NUMERIC), \
                    CAST('a' AS VARCHAR(5)), CAST('a' AS CHAR(5)), CAST('2026-01-01' AS DATE), \
                    CAST('2026-01-01' AS TIMESTAMP), CAST('t' AS BYTEA), CAST('1' AS JSON), \
                    CAST('{1}' AS INT[]) \
             FROM sc_l"
        ),
        [
            "id",
            "int2",
            "int4",
            "int8",
            "float8",
            "bool",
            "numeric",
            "varchar",
            "bpchar",
            "date",
            "timestamp",
            "bytea",
            "json",
            "int4"
        ]
    );

    assert_eq!(
        cols(
            "SELECT 1, id + 1, -id, id = 1, id IS NULL, (id = 1) IS TRUE, \
                    id IS DISTINCT FROM 1, a LIKE 'l%', a || 'x', \
                    ARRAY[1, 2], (ARRAY[1, 2])[1], \
                    COALESCE(k, 1), NULLIF(k, 1), LOWER(a), TRIM(a), \
                    EXISTS(SELECT 1), NOT EXISTS(SELECT 1), \
                    (SELECT id FROM sc_r LIMIT 1), (SELECT 1), ARRAY(SELECT id FROM sc_r) \
             FROM sc_l"
        ),
        [
            "?column?", "?column?", "?column?", "?column?", "?column?", "?column?", "?column?",
            "?column?", "?column?", "array", "array", "coalesce", "nullif", "lower", "btrim",
            "exists", "?column?", "id", "?column?", "array"
        ]
    );

    // Unaliased CASE with ELSE `id` is directly orderable by `id` when unambiguous.
    assert_eq!(
        query_rows(
            &e,
            "SELECT CASE WHEN id = 1 THEN 100 ELSE id END FROM sc_l ORDER BY id DESC LIMIT 1"
        ),
        vec![vec![rizzdb_core::Value::Int64(100)]]
    );

    // RETURNING follows the same FigureColname rules.
    let rizzdb_query::SqlResult::Query(ret) = execute_sql(
        &e,
        "INSERT INTO sc_l VALUES (99, 5, 'x') RETURNING k + 1, CASE WHEN k = 5 THEN 0 ELSE id END, CAST(k AS TEXT)",
    )
    .unwrap() else {
        panic!("expected RETURNING result");
    };
    let ret_names: Vec<&str> = ret.columns().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(ret_names, ["?column?", "id", "k"]);
}

#[test]
fn natural_join_right_duplicates_star_order_from_aliases_and_correlated_join_on() {
    let e = engine();
    execute_sql(&e, "CREATE TABLE sc_s (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    execute_sql(&e, "INSERT INTO sc_s VALUES (1, 10), (2, 20)").unwrap();
    execute_sql(
        &e,
        "CREATE TABLE sc_nat_l (x TEXT, k BIGINT, id BIGINT PRIMARY KEY)",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE sc_nat_r (y TEXT, id BIGINT PRIMARY KEY, k BIGINT)",
    )
    .unwrap();
    execute_sql(&e, "INSERT INTO sc_nat_l VALUES ('lx', 10, 1)").unwrap();
    execute_sql(&e, "INSERT INTO sc_nat_r VALUES ('ry', 1, 10)").unwrap();

    // 1. NATURAL JOIN rejects duplicate common column on the right side.
    let err = execute_sql(
        &e,
        "SELECT * FROM sc_l NATURAL JOIN (SELECT 1 AS k, 2 AS k) d",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ambiguous"), "{err}");

    // 2. SELECT * over NATURAL JOIN puts common columns first in left-hand order, then
    // non-common left columns, then non-common right columns.
    let SqlResult::Query(rs) =
        execute_sql(&e, "SELECT * FROM sc_nat_l NATURAL JOIN sc_nat_r").unwrap()
    else {
        panic!("expected query result");
    };
    let names: Vec<&str> = rs.columns().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["k", "id", "x", "y"]);
    assert_eq!(
        rs.to_rows(),
        vec![vec![
            rizzdb_core::Value::Int64(10),
            rizzdb_core::Value::Int64(1),
            rizzdb_core::Value::text("lx"),
            rizzdb_core::Value::text("ry"),
        ]]
    );

    // 3. Duplicate table names or aliases in one FROM/JOIN are rejected.
    for sql in [
        "SELECT * FROM sc_l, sc_l",
        "SELECT * FROM sc_l a, sc_r a",
        "SELECT * FROM sc_l JOIN sc_l ON true",
        "SELECT * FROM (SELECT 1 AS x) a JOIN (SELECT 2 AS y) a ON true",
    ] {
        let err = execute_sql(&e, sql).unwrap_err().to_string();
        assert!(err.contains("specified more than once"), "{sql}: {err}");
    }

    // 4. Correlated subqueries in INNER JOIN ON and LEFT JOIN ON see both joined tables.
    assert_eq!(
        query_rows(
            &e,
            "SELECT l.id, r.id FROM sc_l l INNER JOIN sc_r r \
             ON l.k = r.k AND EXISTS (SELECT 1 FROM sc_s s WHERE s.id = l.id AND s.v = r.k * 10) \
             ORDER BY l.id, r.id"
        ),
        vec![
            vec![rizzdb_core::Value::Int64(1), rizzdb_core::Value::Int64(1)],
            vec![rizzdb_core::Value::Int64(2), rizzdb_core::Value::Int64(2)],
            vec![rizzdb_core::Value::Int64(2), rizzdb_core::Value::Int64(5)],
        ]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT l.id, r.id FROM sc_l l LEFT JOIN sc_r r \
             ON l.k = r.k AND EXISTS (SELECT 1 FROM sc_s s WHERE s.id = l.id AND s.v = r.k * 10) \
             ORDER BY l.id, r.id"
        ),
        vec![
            vec![rizzdb_core::Value::Int64(1), rizzdb_core::Value::Int64(1)],
            vec![rizzdb_core::Value::Int64(2), rizzdb_core::Value::Int64(2)],
            vec![rizzdb_core::Value::Int64(2), rizzdb_core::Value::Int64(5)],
            vec![rizzdb_core::Value::Int64(3), rizzdb_core::Value::Null],
            vec![rizzdb_core::Value::Int64(4), rizzdb_core::Value::Null],
        ]
    );
}
