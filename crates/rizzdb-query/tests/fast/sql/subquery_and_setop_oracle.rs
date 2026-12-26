//! Systemic perturbation oracle for subquery routing (`Apply`, `CorrelatedLeftJoin`, `soft_in`
//! memory budgets), DML short-circuit `RowExprPlan` guards, and PostgreSQL set-operation
//! (`UNION`/`INTERSECT`/`EXCEPT`) `ORDER BY` output-schema scoping.

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{QueryMemoryPool, SqlResult, Statement, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn exec_under_pool(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    sql: &str,
) -> rizzdb_core::Result<Vec<Vec<Value>>> {
    let stmt = Arc::new(Statement::new().metered(Some(pool)));
    let prep = prepare_sql(sql)?;
    match prep.execute_with(engine, &[], &stmt)? {
        SqlResult::Query(rs) => Ok(rs.to_rows()),
        other => panic!("expected Query for `{sql}`, got {other:?}"),
    }
}

#[test]
fn unrewritable_in_subquery_tight_pool_perturbation_never_panics() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5011)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE outer_t (id BIGINT PRIMARY KEY, flag BOOL, grp TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE big_rhs (y BIGINT PRIMARY KEY, tag TEXT)",
    )
    .unwrap();
    let pad = "p".repeat(120);
    let mut vals_outer = String::from("INSERT INTO outer_t VALUES ");
    for i in 1..=20_i64 {
        if i > 1 {
            vals_outer.push(',');
        }
        vals_outer.push_str(&format!("({i}, {}, '{pad}_{i:04}')", i % 5 == 0));
    }
    execute_sql(&engine, &vals_outer).unwrap();

    let mut vals_rhs = String::from("INSERT INTO big_rhs VALUES ");
    for i in 1..=300_i64 {
        if i > 1 {
            vals_rhs.push(',');
        }
        vals_rhs.push_str(&format!("({i}, '{pad}_{i:04}')"));
    }
    execute_sql(&engine, &vals_rhs).unwrap();

    // Unrewritable `IN (SELECT ...)` shapes (projection, OR predicate, HAVING) whose subquery
    // holds a live DISTINCT / ORDER BY reservation that drops on early exit.
    let queries = [
        "SELECT id, (grp IN (SELECT DISTINCT tag FROM big_rhs)) FROM outer_t ORDER BY id",
        "SELECT id FROM outer_t WHERE flag OR grp IN (SELECT tag FROM big_rhs ORDER BY tag) ORDER BY id",
        "SELECT grp, COUNT(*) FROM outer_t GROUP BY grp HAVING grp IN (SELECT DISTINCT tag FROM big_rhs) ORDER BY grp",
    ];
    let baselines: Vec<Vec<Vec<Value>>> =
        queries.iter().map(|sql| query_rows(&engine, sql)).collect();

    // Sweep QueryMemoryPool ceilings from very tight (4 KiB) to generous (2 MiB): every run must
    // either match the baseline exactly or fail cleanly with `MemoryBudgetExceeded` (never panic)
    // and release every byte back to the pool.
    let mut saw_oom = false;
    for cap in [
        4 * 1024,
        8 * 1024,
        16 * 1024,
        24 * 1024,
        32 * 1024,
        48 * 1024,
        64 * 1024,
        128 * 1024,
        512 * 1024,
        2 * 1024 * 1024,
    ] {
        let pool = QueryMemoryPool::new(cap);
        for (sql, baseline) in queries.iter().zip(&baselines) {
            match exec_under_pool(&engine, &pool, sql) {
                Ok(rows) => assert_eq!(
                    &rows, baseline,
                    "tight pool ({cap} B) result diverged from baseline for `{sql}`"
                ),
                Err(Error::MemoryBudgetExceeded { .. }) => saw_oom = true,
                Err(e) => panic!("unexpected error under pool={cap} B for `{sql}`: {e:?}"),
            }
            assert_eq!(
                pool.used(),
                0,
                "pool leaked bytes after `{sql}` (cap={cap})"
            );
        }
    }
    assert!(
        saw_oom,
        "perturbation sweep must actually exercise tight-pool MemoryBudgetExceeded"
    );
}

#[test]
fn left_join_on_guarded_and_volatile_subqueries_no_recursion_and_exact_short_circuit() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5012)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE a (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE b (id BIGINT PRIMARY KEY, y BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE c (k BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE two_row (v BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE SEQUENCE lj_seq START 1").unwrap();

    execute_sql(&engine, "INSERT INTO a VALUES (1, 10), (2, -5), (3, 0)").unwrap();
    execute_sql(&engine, "INSERT INTO b VALUES (1, 100), (2, 200), (4, 400)").unwrap();
    execute_sql(&engine, "INSERT INTO c VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO two_row VALUES (1), (2)").unwrap();

    // 1. Guarded uncorrelated EXISTS in LEFT JOIN ON (matching & non-matching).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id AND EXISTS (SELECT 1 FROM c WHERE c.k = 1)) ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(3), Value::Null],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id AND EXISTS (SELECT 1 FROM c WHERE c.k = 999)) ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Null],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::Null],
        ]
    );

    // 2. Short-circuit protection in LEFT JOIN ON: when leading conjunct is false for every pair,
    // an erroring RHS subquery is NEVER evaluated.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id + 999 AND (SELECT v FROM two_row) = 1) ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Null],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::Null],
        ]
    );

    // 3. Guarded COALESCE in LEFT JOIN ON short-circuits before erroring subquery.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id AND COALESCE(1, (SELECT v FROM two_row)) = 1) ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(3), Value::Null],
        ]
    );

    // 4. Volatile uncorrelated subquery in LEFT JOIN ON (no stack overflow, evaluates per pair).
    let rows = query_rows(
        &engine,
        "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id AND (SELECT nextval('lj_seq')) > 0) ORDER BY a.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(3), Value::Null],
        ]
    );
    // Only the 2 pairs passing `a.id = b.id` (id=1, id=2) should have advanced `lj_seq`!
    assert_eq!(
        query_rows(&engine, "SELECT nextval('lj_seq')"),
        vec![vec![Value::Int64(3)]]
    );

    // 5. Bare volatile uncorrelated subquery in LEFT JOIN ON (no leading plain_on):
    // `lj_seq` starts at 3, so pairs (1,1)->4 and (1,2)->5 match (<= 5), while the remaining 7
    // pairs return 6..=12 (> 5), yielding 4 rows total and advancing `lj_seq` 9 times to 12.
    let rows = query_rows(
        &engine,
        "SELECT a.id, b.id FROM a LEFT JOIN b ON (SELECT nextval('lj_seq')) <= 5 ORDER BY a.id, b.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::Null],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('lj_seq')"),
        vec![vec![Value::Int64(13)]]
    );

    // 6. Mixed plain_on + guarded correlated OR in LEFT JOIN ON, plus chained INNER -> LEFT JOIN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a LEFT JOIN b ON (a.id = b.id AND (a.x > 0 OR EXISTS (SELECT 1 FROM c WHERE c.k = b.id))) ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::Null],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM a INNER JOIN c ON c.k = a.id LEFT JOIN b ON (b.id = a.id AND EXISTS (SELECT 1 FROM c)) ORDER BY a.id"
        ),
        vec![vec![Value::Int64(1), Value::Int64(1)]]
    );
}

#[test]
fn dml_row_expr_subqueries_preserve_short_circuit_semantics() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5013)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE two_row (v BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE SEQUENCE dml_seq START 1").unwrap();

    execute_sql(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
    execute_sql(&engine, "INSERT INTO two_row VALUES (1), (2)").unwrap();

    // 1. UPDATE SET with untaken CASE branch holding CardinalityViolation subquery.
    execute_sql(
        &engine,
        "UPDATE t SET v = CASE WHEN id = 1 THEN 99 ELSE (SELECT v FROM two_row) END WHERE id = 1",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Int64(1), Value::Int64(99)],
            vec![Value::Int64(2), Value::Int64(20)],
        ]
    );

    // 2. UPDATE SET with untaken CASE branch holding volatile nextval subquery must not advance seq.
    execute_sql(
        &engine,
        "UPDATE t SET v = CASE WHEN id = 999 THEN (SELECT nextval('dml_seq')) ELSE v + 1 END",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Int64(21)],
        ]
    );

    // 3. INSERT VALUES with short-circuited COALESCE must not advance seq.
    execute_sql(
        &engine,
        "INSERT INTO t VALUES (3, COALESCE(7, (SELECT nextval('dml_seq'))))",
    )
    .unwrap();

    // 4. ON CONFLICT DO UPDATE SET + RETURNING short-circuit both volatile and erroring subqueries.
    let ret = match execute_sql(
        &engine,
        "INSERT INTO t VALUES (3, 1) \
         ON CONFLICT (id) DO UPDATE SET v = CASE WHEN EXCLUDED.v = 1 THEN 42 ELSE (SELECT nextval('dml_seq')) END \
         RETURNING id, CASE WHEN id = 3 THEN v ELSE (SELECT v FROM two_row) END",
    )
    .unwrap()
    {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query from RETURNING, got {other:?}"),
    };
    assert_eq!(ret, vec![vec![Value::Int64(3), Value::Int64(42)]]);

    // 5. AND / OR short-circuit in UPDATE SET.
    execute_sql(
        &engine,
        "UPDATE t SET v = CASE WHEN (false AND EXISTS (SELECT v FROM two_row WHERE 1 / 0 = 1)) THEN 0 \
                               WHEN (true OR EXISTS (SELECT v FROM two_row WHERE 1 / 0 = 1)) THEN v + 5 \
                               ELSE 0 END WHERE id = 3",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT v FROM t WHERE id = 3"),
        vec![vec![Value::Int64(47)]]
    );

    // Sequence was NEVER touched by any untaken branch, so first nextval is still 1.
    assert_eq!(
        query_rows(&engine, "SELECT nextval('dml_seq')"),
        vec![vec![Value::Int64(1)]]
    );
}

#[test]
fn set_op_order_by_binds_strictly_against_output_schema() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5014)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t1 (a BIGINT PRIMARY KEY, c BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE t2 (b BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO t1 VALUES (1, 100), (3, 300)").unwrap();
    execute_sql(&engine, "INSERT INTO t2 VALUES (2), (3)").unwrap();

    // Helper: check BOTH `describe` (bind-time) and `execute_sql` reject invalid set-op ORDER BY.
    let assert_setop_err = |sql: &str, expect_unknown_col: bool| {
        let prep = prepare_sql(sql).unwrap();
        let ro = engine.begin_read_only();
        let desc_err = prep
            .describe(&ro)
            .expect_err(&format!("describe must reject `{sql}`"));
        drop(ro);
        let exec_err =
            execute_sql(&engine, sql).expect_err(&format!("execute must reject `{sql}`"));
        for err in [desc_err, exec_err] {
            if expect_unknown_col {
                assert!(
                    matches!(err, Error::UnknownColumnName { .. }),
                    "expected UnknownColumnName for `{sql}`, got {err:?}"
                );
            } else {
                assert!(
                    matches!(err, Error::InvalidQuery { .. }),
                    "expected InvalidQuery for `{sql}`, got {err:?}"
                );
            }
        }
    };

    // Unprojected column from first arm's FROM scope must fail at bind/describe time.
    assert_setop_err("SELECT a FROM t1 UNION SELECT b FROM t2 ORDER BY c", true);
    // Original column name shadowed by output alias must fail at bind/describe time.
    assert_setop_err(
        "SELECT a AS x FROM t1 UNION SELECT b FROM t2 ORDER BY a",
        true,
    );
    // Table-qualified column in set-op ORDER BY is invalid in PostgreSQL.
    assert_setop_err(
        "SELECT a FROM t1 UNION SELECT b FROM t2 ORDER BY t1.a",
        false,
    );
    // Expressions and aggregates in set-op ORDER BY are invalid in PostgreSQL.
    assert_setop_err(
        "SELECT a AS x FROM t1 UNION SELECT b FROM t2 ORDER BY x + 1",
        false,
    );
    assert_setop_err(
        "SELECT a FROM t1 INTERSECT SELECT b FROM t2 ORDER BY COUNT(*)",
        false,
    );
    // Ambiguous duplicate output column name in set-op ORDER BY.
    assert_setop_err(
        "SELECT a AS x, c AS x FROM t1 UNION SELECT b, b FROM t2 ORDER BY x",
        false,
    );
    // Non-orderable unified output type (`NULL` + `JSON`) caught against unified output schema.
    assert_setop_err(
        "SELECT NULL UNION SELECT '{\"k\":1}'::json ORDER BY 1",
        false,
    );

    // Valid output alias and ordinal ORDER BY across UNION, INTERSECT, EXCEPT work identically.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a AS x FROM t1 UNION SELECT b FROM t2 ORDER BY x DESC"
        ),
        vec![
            vec![Value::Int64(3)],
            vec![Value::Int64(2)],
            vec![Value::Int64(1)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a AS x FROM t1 INTERSECT SELECT b FROM t2 ORDER BY x"
        ),
        vec![vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a AS x FROM t1 EXCEPT SELECT b FROM t2 ORDER BY 1"
        ),
        vec![vec![Value::Int64(1)]]
    );
}
