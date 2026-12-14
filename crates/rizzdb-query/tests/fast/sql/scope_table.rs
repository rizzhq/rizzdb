//! The FROM clause's scoping rules (ADR-0068) as one table: each query runs, its statement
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
