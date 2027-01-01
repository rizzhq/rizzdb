//! Integration, SQLSTATE, and bounded-memory spill tests for row constructors, tuple comparisons,
//! multi-column `IN` / `NOT IN`, and `SELECT DISTINCT ON (...)`.

use std::sync::Arc;

use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{Error, QueryErrorKind, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with, prepare_sql,
};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn open_mem_engine(seed: u64) -> Engine {
    let vfs = Arc::new(SimVfs::new(seed));
    Engine::create(vfs, EngineConfig::default()).expect("create engine")
}

fn scalar_val(engine: &Engine, sql: &str) -> Value {
    let rows = query_rows(engine, sql);
    assert_eq!(rows.len(), 1, "expected 1 row for {sql}, got {rows:?}");
    assert_eq!(rows[0].len(), 1, "expected 1 col for {sql}, got {rows:?}");
    rows[0][0].clone()
}

fn assert_query_err(engine: &Engine, sql: &str, expected: QueryErrorKind) {
    let err = execute_sql(engine, sql).expect_err(&format!("expected error for {sql}"));
    match err {
        Error::InvalidQuery { kind, .. } => assert_eq!(
            kind, expected,
            "unexpected QueryErrorKind for {sql}: got {err:?}"
        ),
        other => panic!("expected InvalidQuery({expected:?}) for {sql}, got {other:?}"),
    }
}

fn assert_unsupported(engine: &Engine, sql: &str) {
    let err = execute_sql(engine, sql).expect_err(&format!("expected Unsupported for {sql}"));
    assert!(
        matches!(err, Error::Unsupported { .. }),
        "expected Error::Unsupported (0A000) for {sql}, got {err:?}"
    );
}

#[test]
fn row_constructors_comparisons_and_errors() {
    let engine = open_mem_engine(301);

    // Basic equality, inequality, and lexicographic ordering (2-col, 3-col, 1-col ROW()).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (1, 2) = (1, 2), (1, 2) = (1, 3), (1, 2) <> (1, 3), (1, 2) <> (1, 2),
                    ROW(1) = ROW(1), ROW(1) < ROW(2), (1, 2, 3) < (1, 2, 4), (1, 2, 3) >= (1, 2, 3)"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );

    // PostgreSQL 3VL NULL short-circuiting.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (1, NULL) < (2, 0), (1, NULL) < (1, 0), (2, NULL) < (1, 0),
                    (1, NULL) = (2, 0), (1, NULL) = (1, 0),
                    (1, NULL) <> (2, 0), (1, NULL) <> (1, 0),
                    (NULL, 1) < (1, 2), (NULL, 1) = (1, 2)"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Null,
            Value::Bool(false),
            Value::Bool(false),
            Value::Null,
            Value::Bool(true),
            Value::Null,
            Value::Null,
            Value::Bool(false),
        ]]
    );

    // Composite IS NULL vs IS NOT NULL vs NOT (... IS NULL).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (NULL, NULL) IS NULL, (NULL, NULL) IS NOT NULL,
                    (1, NULL) IS NULL, (1, NULL) IS NOT NULL, NOT ((1, NULL) IS NULL),
                    (1, 2) IS NULL, (1, 2) IS NOT NULL,
                    ROW(NULL) IS NULL, ROW(NULL) IS NOT NULL,
                    ROW() IS NULL, ROW() IS NOT NULL"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );

    // IS [NOT] DISTINCT FROM (including ROW() and ROW(...) vs NULL).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (1, NULL) IS DISTINCT FROM (1, NULL),
                    (1, NULL) IS NOT DISTINCT FROM (1, NULL),
                    (1, NULL) IS DISTINCT FROM (1, 2),
                    (1, NULL) IS DISTINCT FROM NULL,
                    (NULL, NULL) IS DISTINCT FROM NULL,
                    ROW() IS DISTINCT FROM ROW(),
                    ROW() IS NOT DISTINCT FROM ROW()"
        ),
        vec![vec![
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
        ]]
    );

    // Row BETWEEN / NOT BETWEEN / BETWEEN SYMMETRIC.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (2, 5) BETWEEN (2, 1) AND (2, 9),
                    (2, 5) NOT BETWEEN (2, 1) AND (2, 4),
                    (2, 5) BETWEEN SYMMETRIC (3, 0) AND (1, 9),
                    (2, 5) NOT BETWEEN SYMMETRIC (3, 0) AND (2, 6)"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );

    // Parameters ($1, $2), mixed numeric/date types, and keyset pagination on a table.
    execute_sql(
        &engine,
        "CREATE TABLE items (a INT, b INT, s TEXT, j JSONB, PRIMARY KEY (a, b))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items VALUES
         (1, 10, 'x', '{\"k\":1}'::jsonb),
         (1, 20, 'y', '{\"k\":2}'::jsonb),
         (2, 10, 'z', '{\"k\":1}'::jsonb),
         (2, 20, 'w', '{\"k\":2}'::jsonb)",
    )
    .unwrap();
    let res = prepare_sql("SELECT a, b FROM items WHERE (a, b) > ($1, $2) ORDER BY a, b")
        .unwrap()
        .execute(&engine, &[Value::Int32(1), Value::Int32(15)])
        .unwrap();
    let rows = match res {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query, got {other:?}"),
    };
    assert_eq!(
        rows,
        vec![
            vec![Value::Int32(1), Value::Int32(20)],
            vec![Value::Int32(2), Value::Int32(10)],
            vec![Value::Int32(2), Value::Int32(20)],
        ]
    );
    // JSONB equality in row comparison succeeds; ordered JSONB row comparison fails.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a, b FROM items WHERE (j, a) = ('{\"k\":1}'::jsonb, 2)"
        ),
        vec![vec![Value::Int32(2), Value::Int32(10)]]
    );
    assert_query_err(
        &engine,
        "SELECT * FROM items WHERE (j, a) < ('{\"k\":2}'::jsonb, 2)",
        QueryErrorKind::Syntax,
    );

    // SQLSTATE error checks.
    assert_query_err(&engine, "SELECT (1, 2) = (1, 2, 3)", QueryErrorKind::Syntax);
    assert_query_err(
        &engine,
        "SELECT (1, 'a'::text) = (1, 2)",
        QueryErrorKind::UndefinedFunction,
    );
    assert!(matches!(
        execute_sql(&engine, "SELECT (1, 'a') = (1, 2)"),
        Err(Error::InvalidValue { .. })
    ));
    assert_query_err(
        &engine,
        "SELECT (1, 2) = 1",
        QueryErrorKind::UndefinedFunction,
    );
    assert_query_err(
        &engine,
        "SELECT ROW(1) = 1",
        QueryErrorKind::UndefinedFunction,
    );
    assert_query_err(
        &engine,
        "SELECT (1, 2) IN (1, 2)",
        QueryErrorKind::UndefinedFunction,
    );
    assert_query_err(
        &engine,
        "SELECT ROW(1) IN ((1))",
        QueryErrorKind::UndefinedFunction,
    );
    assert_unsupported(&engine, "SELECT ROW(1, 2)");
    assert_unsupported(&engine, "SELECT (1, 2)");
    assert_unsupported(&engine, "SELECT (1, (2, 3)) = (1, (2, 3))");
    assert_unsupported(&engine, "SELECT ROW() = ROW()");
    assert_unsupported(&engine, "SELECT ROW() < ROW()");
    assert_unsupported(&engine, "SELECT ROW() IN (ROW())");
}

#[test]
fn multi_column_in_list_subquery_and_correlated() {
    let engine = open_mem_engine(302);

    // Exact 3VL NULL matrix for multi-column IN and NOT IN value lists.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (1, 2) IN ((1, 2), (3, 4)),
                    (1, 2) IN ((1, 2), (1, NULL)),
                    (1, 2) NOT IN ((1, 2), (1, NULL)),
                    (1, 2) IN ((1, NULL), (2, 2)),
                    (1, 2) NOT IN ((1, NULL), (2, 2)),
                    (1, 2) NOT IN ((2, NULL), (3, 4)),
                    (1, NULL) IN ((2, 10), (3, 20)),
                    (1, NULL) IN ((1, 10), (3, 20)),
                    (1, NULL) NOT IN ((2, 10), (3, 20)),
                    (1, NULL) NOT IN ((1, 10), (3, 20)),
                    ROW(1) IN (ROW(1), ROW(2))"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Null,
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Null,
            Value::Bool(true),
            Value::Null,
            Value::Bool(true),
        ]]
    );

    // Volatile LHS in RowInList must evaluate ONCE per row, not once per RHS tuple.
    execute_sql(&engine, "CREATE SEQUENCE row_in_seq").unwrap();
    assert_eq!(
        scalar_val(
            &engine,
            "SELECT (nextval('row_in_seq'), 1) IN ((1, 2), (1, 3), (1, 1))"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        scalar_val(&engine, "SELECT nextval('row_in_seq')"),
        Value::Int64(2)
    );

    // Large multi-column IN list (> EVAL_MAX_DEPTH = 128) runs iteratively without depth error.
    let tuples: Vec<String> = (1..=200).map(|i| format!("({i}, {})", i * 10)).collect();
    let big_in = format!("SELECT (199, 1990) IN ({})", tuples.join(", "));
    assert_eq!(scalar_val(&engine, &big_in), Value::Bool(true));

    // Multi-column IN / NOT IN with VALUES, subqueries, empty subqueries, ANY/ALL, correlated, DML.
    execute_sql(&engine, "CREATE TABLE l (id INT PRIMARY KEY, a INT, b INT)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE r (id INT PRIMARY KEY, x INT, y INT, tag INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO l VALUES (1, 1, 10), (2, 1, NULL), (3, 2, 20), (4, NULL, NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO r VALUES (1, 1, 10, 1), (2, 2, NULL, 1), (3, 3, 30, 2)",
    )
    .unwrap();

    // Uncorrelated IN / NOT IN / = ANY / <> ALL.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) IN (SELECT x, y FROM r) ORDER BY id"
        ),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) = ANY (SELECT x, y FROM r) ORDER BY id"
        ),
        vec![vec![Value::Int32(1)]]
    );
    // (1, NULL) matches x=1 on col0 so col1 NULL -> UNKNOWN (excluded from NOT IN).
    // (2, 20) matches (2, NULL) -> UNKNOWN. (NULL, NULL) -> UNKNOWN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) NOT IN (SELECT x, y FROM r) ORDER BY id"
        ),
        Vec::<Vec<Value>>::new()
    );
    // Empty subquery: NOT IN is TRUE for ALL rows including NULLs!
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) NOT IN (SELECT x, y FROM r WHERE tag = 99) ORDER BY id"
        ),
        vec![
            vec![Value::Int32(1)],
            vec![Value::Int32(2)],
            vec![Value::Int32(3)],
            vec![Value::Int32(4)],
        ]
    );
    // VALUES subquery + <> ALL.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) <> ALL (VALUES (2, 20), (9, 90)) ORDER BY id"
        ),
        vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]
    );

    // Correlated multi-column IN (decorrelated semi-join) and NOT IN (Apply).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM l WHERE (a, b) IN (SELECT x, y FROM r WHERE r.tag = l.id) ORDER BY id"
        ),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, (a, b) NOT IN (SELECT x, y FROM r WHERE r.tag = l.id)
             FROM l ORDER BY id"
        ),
        vec![
            vec![Value::Int32(1), Value::Bool(false)],
            vec![Value::Int32(2), Value::Bool(true)],
            vec![Value::Int32(3), Value::Bool(true)],
            vec![Value::Int32(4), Value::Bool(true)],
        ]
    );

    // Multi-column IN in UPDATE and DELETE.
    execute_sql(
        &engine,
        "UPDATE l SET b = 99 WHERE (a, b) IN (SELECT x, y FROM r)",
    )
    .unwrap();
    execute_sql(&engine, "DELETE FROM l WHERE (a, b) IN ((1, 99), (2, 20))").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id FROM l ORDER BY id"),
        vec![vec![Value::Int32(2)], vec![Value::Int32(4)]]
    );

    // Subquery column count mismatch errors (42601).
    assert_query_err(
        &engine,
        "SELECT (1, 2) IN (SELECT 1)",
        QueryErrorKind::Syntax,
    );
    assert_query_err(
        &engine,
        "SELECT (1, 2) IN (SELECT 1, 2, 3)",
        QueryErrorKind::Syntax,
    );
}

#[test]
fn select_distinct_on_semantics_and_errors() {
    let engine = open_mem_engine(303);
    execute_sql(
        &engine,
        "CREATE TABLE ev (id INT PRIMARY KEY, grp INT, sub INT, score INT, label TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO ev VALUES
         (1, 1, 1, 10, 'a'),
         (2, 1, 1, 30, 'b'),
         (3, 1, 2, 20, 'c'),
         (4, 2, 1, 50, 'd'),
         (5, 2, 1, 40, 'e'),
         (6, NULL, 1, 15, 'n1'),
         (7, NULL, 1, 25, 'n2'),
         (8, 3, NULL, 5, 'x')",
    )
    .unwrap();

    // Basic DISTINCT ON with tie-breaker and NULL collapsing.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp) grp, id, score FROM ev ORDER BY grp ASC NULLS LAST, score DESC, id"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(2), Value::Int32(30)],
            vec![Value::Int32(2), Value::Int32(4), Value::Int32(50)],
            vec![Value::Int32(3), Value::Int32(8), Value::Int32(5)],
            vec![Value::Null, Value::Int32(7), Value::Int32(25)],
        ]
    );

    // Multi-column DISTINCT ON in permuted ORDER BY order + LIMIT/OFFSET after DISTINCT ON.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (sub, grp) grp, sub, id
             FROM ev ORDER BY grp ASC NULLS LAST, sub ASC NULLS LAST, score DESC
             LIMIT 2 OFFSET 1"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(2), Value::Int32(3)],
            vec![Value::Int32(2), Value::Int32(1), Value::Int32(4)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp) grp, id FROM ev ORDER BY grp, id LIMIT 0"
        ),
        Vec::<Vec<Value>>::new()
    );

    // Strict-prefix ORDER BY appends remaining DISTINCT ON keys ASC NULLS LAST; repeated ORDER BY
    // target after tie-breaker is accepted (matching PG 19).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp) grp, id FROM ev ORDER BY grp, score DESC, grp"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(2)],
            vec![Value::Int32(2), Value::Int32(4)],
            vec![Value::Int32(3), Value::Int32(8)],
            vec![Value::Null, Value::Int32(7)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp, grp) grp, id FROM ev ORDER BY grp, id"
        )
        .len(),
        4
    );

    // Expression, alias, and ordinal in DISTINCT ON.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (1) COALESCE(grp, -1) AS g, id FROM ev ORDER BY g, id DESC"
        ),
        vec![
            vec![Value::Int32(-1), Value::Int32(7)],
            vec![Value::Int32(1), Value::Int32(3)],
            vec![Value::Int32(2), Value::Int32(5)],
            vec![Value::Int32(3), Value::Int32(8)],
        ]
    );

    // DISTINCT ON with GROUP BY, window functions, SRFs, CTEs, and UNION.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp) grp, sub, SUM(score) AS tot
             FROM ev GROUP BY grp, sub
             ORDER BY grp ASC NULLS LAST, SUM(score) DESC, sub"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(1), Value::Int64(40)],
            vec![Value::Int32(2), Value::Int32(1), Value::Int64(90)],
            vec![Value::Int32(3), Value::Null, Value::Int64(5)],
            vec![Value::Null, Value::Int32(1), Value::Int64(40)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (r) RANK() OVER (PARTITION BY grp ORDER BY score DESC) AS r, id
             FROM ev WHERE grp IS NOT NULL
             ORDER BY r, id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int32(2)],
            vec![Value::Int64(2), Value::Int32(3)],
            vec![Value::Int64(3), Value::Int32(1)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (v) v, grp
             FROM (SELECT grp, unnest(ARRAY[10, 20]) AS v FROM ev WHERE id IN (1, 4)) q
             ORDER BY v, grp DESC"
        ),
        vec![
            vec![Value::Int32(10), Value::Int32(2)],
            vec![Value::Int32(20), Value::Int32(2)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (grp) grp FROM ev WHERE grp IS NOT NULL
             UNION ALL
             SELECT 99 ORDER BY 1"
        ),
        vec![
            vec![Value::Int32(1)],
            vec![Value::Int32(2)],
            vec![Value::Int32(3)],
            vec![Value::Int32(99)],
        ]
    );

    // EXPLAIN shows UniqueOn above Sort.
    let plan_text = match execute_sql(
        &engine,
        "EXPLAIN SELECT DISTINCT ON (grp) grp, id FROM ev ORDER BY grp, score DESC",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        plan_text.contains("UniqueOn [") && plan_text.contains("Sort ["),
        "expected UniqueOn and Sort in EXPLAIN:\n{plan_text}"
    );

    // Error SQLSTATEs.
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON (grp) grp, id FROM ev ORDER BY id",
        QueryErrorKind::InvalidColumnReference,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON (grp, sub) grp, sub, id FROM ev ORDER BY grp, score, sub",
        QueryErrorKind::InvalidColumnReference,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON (0) grp FROM ev",
        QueryErrorKind::InvalidColumnReference,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON (-1) grp FROM ev",
        QueryErrorKind::InvalidColumnReference,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON (99) grp FROM ev",
        QueryErrorKind::InvalidColumnReference,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON ('1') grp FROM ev",
        QueryErrorKind::Syntax,
    );
    assert_query_err(
        &engine,
        "SELECT DISTINCT ON () grp FROM ev",
        QueryErrorKind::Syntax,
    );
    assert_unsupported(
        &engine,
        "SELECT DISTINCT ON (grp) grp FROM ev ORDER BY grp FOR UPDATE",
    );
    assert_unsupported(
        &engine,
        "SELECT DISTINCT ON (grp) grp FROM ev ORDER BY grp FOR SHARE",
    );
}

#[test]
#[allow(clippy::disallowed_methods)]
fn between_symmetric_deep_nesting_stays_linear_and_fast() {
    let engine = open_mem_engine(305);
    let mut expr = "TRUE".to_owned();
    for _ in 0..15 {
        expr = format!("({expr} BETWEEN SYMMETRIC FALSE AND TRUE)");
    }
    let sql = format!("SELECT {expr}");
    let start = std::time::Instant::now();
    let val = scalar_val(&engine, &sql);
    let elapsed = start.elapsed();
    assert_eq!(val, Value::Bool(true));
    assert!(
        elapsed < std::time::Duration::from_millis(50),
        "depth-15 nested BETWEEN SYMMETRIC took {elapsed:?}, expected < 50ms"
    );

    // Also verify NOT BETWEEN SYMMETRIC and non-leaf 3VL NULL matrix.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (2 + 3) BETWEEN SYMMETRIC 10 AND 1,
                    (2 + 3) BETWEEN SYMMETRIC 10 AND 6,
                    (2 + 3) NOT BETWEEN SYMMETRIC 10 AND 1,
                    (2 + 3) BETWEEN SYMMETRIC NULL AND 10,
                    (2 + 3) BETWEEN SYMMETRIC NULL AND 3,
                    (NULL::int + 1) BETWEEN SYMMETRIC 1 AND 10"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
}

#[test]
fn distinct_on_and_row_in_spill_under_tight_memory() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine(304);
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE big (id INT PRIMARY KEY, grp INT, score INT, payload TEXT){with_clause}"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE keys (id INT PRIMARY KEY, grp INT, score INT, pad TEXT){with_clause}"
            ),
        )
        .unwrap();
        // 1,200 rows x ~160B payload (~192 KiB) forces RunSorter spill and RowInValueSet ->
        // spillable semi-join fallback under a 96 KiB QueryMemoryPool while staying well < 1s.
        execute_sql(
            &engine,
            "INSERT INTO big
             SELECT g, g % 120, (g * 37) % 1000, lpad(CAST(g AS TEXT), 6, '0') || repeat('x', 150)
             FROM generate_series(1, 1200) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO keys
             SELECT g, g % 120, (g * 37) % 1000, repeat('y', 150)
             FROM generate_series(1, 1200) g
             WHERE g % 2 = 0",
        )
        .unwrap();

        // 1. DISTINCT ON + LIMIT + OFFSET spilling through RunSorter + O(1)-RAM UniqueOnIter.
        let sql_don = "SELECT DISTINCT ON (grp) grp, id, score, payload
                       FROM big
                       ORDER BY grp ASC, score DESC, id ASC
                       LIMIT 15 OFFSET 5";
        let expected_don = query_rows(&engine, sql_don);
        let pool_don = QueryMemoryPool::new(96 * 1024);
        let st_don = Arc::new(
            Statement::new()
                .metered(Some(&pool_don))
                .without_free_allowance(),
        );
        let (res_don, prof_don) = capture(|| execute_sql_with(&engine, sql_don, &st_don));
        let rows_don =
            match res_don.unwrap_or_else(|e| panic!("DISTINCT ON spill failed ({layout}): {e}")) {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
        drop(st_don);
        assert_eq!(pool_don.used(), 0, "pool leaked DISTINCT ON ({layout})");
        assert!(
            prof_don.counter(Counter::SpillBytes) > 0,
            "expected DISTINCT ON spill under 96 KiB budget ({layout})"
        );
        assert_eq!(
            rows_don, expected_don,
            "DISTINCT ON spill mismatch ({layout})"
        );

        // 2. Multi-column uncorrelated IN subquery falling back to spillable semi-join under 96 KiB.
        let sql_in = "SELECT id FROM big
                      WHERE (grp, score) IN (SELECT grp, score FROM keys)
                      ORDER BY id
                      LIMIT 25";
        let expected_in = query_rows(&engine, sql_in);
        let pool_in = QueryMemoryPool::new(96 * 1024);
        let st_in = Arc::new(
            Statement::new()
                .metered(Some(&pool_in))
                .without_free_allowance(),
        );
        let (res_in, prof_in) = capture(|| execute_sql_with(&engine, sql_in, &st_in));
        let rows_in =
            match res_in.unwrap_or_else(|e| panic!("multi-col IN spill failed ({layout}): {e}")) {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
        drop(st_in);
        assert_eq!(pool_in.used(), 0, "pool leaked multi-col IN ({layout})");
        assert!(
            prof_in.counter(Counter::SpillBytes) > 0,
            "expected multi-col IN semi-join spill under 96 KiB budget ({layout})"
        );
        assert_eq!(
            rows_in, expected_in,
            "multi-col IN spill mismatch ({layout})"
        );
    }
}

#[test]
fn drop_index_cascade_lag_defaults_row_null_and_distinct_order() {
    let engine = open_mem_engine(309);

    // 1. DROP INDEX ... [CASCADE | RESTRICT] with dependent foreign key.
    execute_sql(&engine, "CREATE TABLE p (id INT PRIMARY KEY, code INT)").unwrap();
    execute_sql(&engine, "CREATE UNIQUE INDEX p_code_uidx ON p (code)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c (id INT PRIMARY KEY, p_code INT REFERENCES p(code))",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p VALUES (1, 10)").unwrap();
    execute_sql(&engine, "INSERT INTO c VALUES (1, 10)").unwrap();
    assert!(execute_sql(&engine, "DROP INDEX p_code_uidx").is_err());
    assert!(execute_sql(&engine, "DROP INDEX p_code_uidx RESTRICT").is_err());
    execute_sql(&engine, "DROP INDEX p_code_uidx CASCADE").unwrap();
    // Dependent FK was dropped with the index, so non-matching child insert now succeeds.
    execute_sql(&engine, "INSERT INTO c VALUES (2, 999)").unwrap();
    execute_sql(&engine, "DROP INDEX IF EXISTS no_such_idx CASCADE").unwrap();
    execute_sql(&engine, "DROP INDEX IF EXISTS no_such_idx RESTRICT").unwrap();

    // 2. 3-arg LAG/LEAD default type validation.
    assert_eq!(
        scalar_val(&engine, "SELECT LAG(1, 1, '42') OVER ()"),
        Value::Int32(42)
    );
    assert!(execute_sql(&engine, "SELECT LAG(1, 1, true) OVER ()").is_err());
    assert!(execute_sql(&engine, "SELECT LEAD('a'::text, 1, 42) OVER ()").is_err());
    assert!(
        execute_sql(
            &engine,
            "SELECT LAG(id, 1, UPPER('bad')) OVER (ORDER BY id) FROM p"
        )
        .is_err()
    );
    assert!(matches!(
        execute_sql(&engine, "SELECT LAG(1, 1, 'hello') OVER ()"),
        Err(Error::InvalidValue { .. })
    ));

    // 3. ROW(e1, e2) op NULL evaluates elements instead of short-circuiting.
    assert_eq!(scalar_val(&engine, "SELECT ROW() = NULL"), Value::Null);
    assert_eq!(scalar_val(&engine, "SELECT ROW(1, 2) = NULL"), Value::Null);
    assert!(matches!(
        execute_sql(&engine, "SELECT ROW(1 / 0, 2) = NULL"),
        Err(Error::DivisionByZero)
    ));
    assert!(matches!(
        execute_sql(&engine, "SELECT ROW(1, 1 / 0) <> NULL"),
        Err(Error::DivisionByZero)
    ));
    assert!(matches!(
        execute_sql(&engine, "SELECT NULL = ROW(1 / 0, 2)"),
        Err(Error::DivisionByZero)
    ));
    assert_query_err(&engine, "SELECT () = NULL", QueryErrorKind::Syntax);

    // 4. Nested array subscripts preserve underlying element type.
    assert_eq!(
        scalar_val(
            &engine,
            "SELECT (ARRAY[ARRAY[10, 20], ARRAY[30, 40]])[1][2] > 15"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        scalar_val(&engine, "SELECT ('{{10,20},{30,40}}'::int4[])[2][1] + 5"),
        Value::Int32(35)
    );

    // 5. Plain SELECT DISTINCT matches subquery/expression ORDER BY modulo scope.
    assert_eq!(
        query_rows(&engine, "SELECT DISTINCT (SELECT 1) ORDER BY (SELECT 1)"),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT DISTINCT (id + 1) FROM c ORDER BY (id + 1)"),
        vec![vec![Value::Int32(2)], vec![Value::Int32(3)]]
    );
}
