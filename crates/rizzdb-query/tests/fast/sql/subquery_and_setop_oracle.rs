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
    let stmt = Arc::new(
        Statement::new()
            .metered(Some(pool))
            .without_free_allowance(),
    );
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

#[test]
fn exec_subq_r6_correlated_filter_guards_apply_order_empty_where_and_spilled_windows() {
    use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, prepare_sql};
    use rizzdb_txn::RowStorage;

    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        stream_batch_rows: 32,
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;
    let engine = Engine::create(Arc::new(SimVfs::new(0x2806)), cfg).unwrap();

    execute_sql(&engine, "CREATE TABLE t_out (id INT PRIMARY KEY, k INT)").unwrap();
    execute_sql(&engine, "CREATE TABLE t_ok (k INT)").unwrap();
    execute_sql(&engine, "CREATE TABLE t_two (k INT, v INT)").unwrap();
    execute_sql(&engine, "INSERT INTO t_out VALUES (1, 10), (2, 20)").unwrap();
    execute_sql(&engine, "INSERT INTO t_ok VALUES (10)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_two VALUES (10, 100), (20, 1), (20, 2)",
    )
    .unwrap();

    // 1. P0 #1: Correlated WHERE must filter out id=2 BEFORE evaluating correlated/uncorrelated
    // SELECT-list subqueries (which would throw CardinalityViolation on id=2).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT o.id, (SELECT v FROM t_two w WHERE w.k = o.k) \
             FROM t_out o \
             WHERE EXISTS (SELECT 1 FROM t_ok ok WHERE ok.k = o.k) \
             ORDER BY o.id"
        ),
        vec![vec![Value::Int32(1), Value::Int32(100)]]
    );
    // Same when correlated WHERE filters out ALL rows and SELECT has an uncorrelated multi-row scalar.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT v FROM t_two) \
             FROM t_out o \
             WHERE EXISTS (SELECT 1 FROM t_ok ok WHERE ok.k = o.k + 999)"
        ),
        Vec::<Vec<Value>>::new()
    );

    // 2. P0 #2: Guard-position uncorrelated subqueries in CASE / AND / OR / COALESCE must be
    // pulled into slots so guarded branches short-circuit cleanly without eager evaluation.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT CASE WHEN (SELECT false) THEN (SELECT 1 / 0) ELSE 42 END"
        ),
        vec![vec![Value::Int32(42)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT (SELECT false) AND ((SELECT 1 / 0) = 1)"),
        vec![vec![Value::Bool(false)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT (SELECT true) OR ((SELECT 1 / 0) = 1)"),
        vec![vec![Value::Bool(true)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COALESCE((SELECT 7), (SELECT 1 / 0))"),
        vec![vec![Value::Int32(7)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT CASE (SELECT 1) WHEN (SELECT 1) THEN 99 ELSE (SELECT 1 / 0) END"
        ),
        vec![vec![Value::Int32(99)]]
    );
    // Guarded uncorrelated subquery in RIGHT JOIN ON short-circuits cleanly behind `false AND ...`
    // via lazy InitPlan evaluation, emitting the unmatched right row with NULL left columns.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT o.id FROM t_out o RIGHT JOIN t_ok ok \
             ON (o.k = ok.k AND false AND (SELECT 1 / 0) = 1)"
        ),
        vec![vec![Value::Null]]
    );

    // 3. P1 #3: Apply::run must evaluate multi-step volatile expressions row-major (row 0 step 0,
    // row 0 step 1, row 1 step 0, row 1 step 1), NOT column-major.
    execute_sql(&engine, "CREATE SEQUENCE apply_ord_seq START 1").unwrap();
    let seq_rows = query_rows(
        &engine,
        "SELECT o.id, \
                (SELECT nextval('apply_ord_seq') WHERE o.id > 0) AS a, \
                (SELECT nextval('apply_ord_seq') WHERE o.id > 0) AS b \
         FROM t_out o ORDER BY o.id",
    );
    assert_eq!(
        seq_rows,
        vec![
            vec![Value::Int32(1), Value::Int64(1), Value::Int64(2)],
            vec![Value::Int32(2), Value::Int64(3), Value::Int64(4)],
        ]
    );

    // 4. P1 #4: Uncorrelated SELECT-list scalar subquery with `WHERE false` / empty filtered WHERE
    // must return 0 rows instead of throwing CardinalityViolation.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT v FROM t_two) FROM t_out WHERE false"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT v FROM t_two) FROM t_out WHERE id = -999"
        ),
        Vec::<Vec<Value>>::new()
    );

    // 5. P1 #5 & P2 #6: General spilled window frames (`ROWS`, `GROUPS`, `RANGE`) under a tight
    // query pool must match in-memory results with exact parity and validate temporal RANGE offsets.
    execute_sql(
        &engine,
        "CREATE TABLE win_spill (id INT PRIMARY KEY, k INT, d DATE, v INT, pad TEXT)",
    )
    .unwrap();
    let pad = "w".repeat(160);
    let vals: Vec<String> = (0..180)
        .map(|i| {
            let k = (i / 3) * 10;
            let day = (i % 28) + 1;
            format!(
                "({i}, {k}, DATE '2026-01-{day:02}', {}, '{pad}')",
                (i % 17) + 1
            )
        })
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO win_spill VALUES {}", vals.join(", ")),
    )
    .unwrap();

    let mgr = engine.memory_manager();
    let big_pool = QueryMemoryPool::with_manager(32 << 20, mgr.clone());
    // Tight pool forces partition spooling to SpillFile while staying above minimum scan batch.
    let spill_pool = QueryMemoryPool::with_manager(24 * 1024, mgr.clone());

    let run_with_pool =
        |pool: &Arc<QueryMemoryPool>, sql: &str| -> Result<Vec<Vec<Value>>, Error> {
            let prep = prepare_sql(sql)?;
            let st = Arc::new(Statement::new().metered(Some(pool)));
            let ro = engine.begin_read_only();
            let mut out = Vec::new();
            let res = st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(b) = item {
                        for r in 0..b.len() {
                            out.push(b.columns().iter().map(|c| c.get(r)).collect());
                        }
                    }
                    Ok(())
                })
            });
            drop(ro);
            res.map(|_| out)
        };

    for sql in [
        // Suffix frame (`CURRENT ROW AND UNBOUNDED FOLLOWING`)
        "SELECT id, \
                SUM(v) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING), \
                COUNT(*) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING), \
                FIRST_VALUE(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 4 FOLLOWING), \
                LAST_VALUE(v) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING), \
                NTH_VALUE(v, 2) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 3 FOLLOWING) \
         FROM win_spill ORDER BY id",
        // General `GROUPS` frame
        "SELECT id, \
                SUM(v) OVER (ORDER BY k GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING), \
                MIN(v) OVER (ORDER BY k GROUPS BETWEEN CURRENT ROW AND 2 FOLLOWING), \
                LAST_VALUE(k) OVER (ORDER BY k GROUPS BETWEEN 2 PRECEDING AND 1 PRECEDING) \
         FROM win_spill ORDER BY id",
        // General `RANGE` frame (both ASC and DESC)
        "SELECT id, \
                SUM(v) OVER (ORDER BY k RANGE BETWEEN 10 PRECEDING AND 10 FOLLOWING), \
                MAX(v) OVER (ORDER BY k DESC RANGE BETWEEN 20 PRECEDING AND 10 FOLLOWING), \
                FIRST_VALUE(k) OVER (ORDER BY k RANGE BETWEEN 10 PRECEDING AND 10 FOLLOWING) \
         FROM win_spill ORDER BY id",
    ] {
        let want = run_with_pool(&big_pool, sql).unwrap();
        let got = run_with_pool(&spill_pool, sql).unwrap();
        assert_eq!(got, want, "spilled window frame mismatch for: {sql}");
        assert_eq!(spill_pool.used(), 0);
    }

    // P2 #6: Spilled `LAST_VALUE` with temporal `ORDER BY` and non-interval numeric RANGE offset
    // must reject identically to in-memory evaluation.
    let bad_temporal_sql = "SELECT LAST_VALUE(v) OVER (ORDER BY d RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM win_spill";
    assert!(matches!(
        run_with_pool(&big_pool, bad_temporal_sql),
        Err(Error::InvalidQuery { .. })
    ));
    assert!(matches!(
        run_with_pool(&spill_pool, bad_temporal_sql),
        Err(Error::InvalidQuery { .. })
    ));
}

#[test]
fn exec_subq_r7_probe_having_defer_short_circuit_and_in_lhs_oracle() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x50B7)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE empty_t (id INT PRIMARY KEY, x INT)").unwrap();
    execute_sql(&engine, "CREATE TABLE empty_u (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE t (id INT PRIMARY KEY, g INT, x INT)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE u (id INT PRIMARY KEY, g INT, flag BOOL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t VALUES (1, 0, 0), (2, 2, 1), (3, 4, 0)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO u VALUES (1, 2, false), (2, 2, true), (3, 4, false)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE SEQUENCE s_hav_r7").unwrap();

    // 1. P0-1: `probe_is_empty` strips `JOIN ON` subqueries and plans directly via `select::plan`
    // (no stack overflow / infinite mutual recursion on `JOIN ON (SELECT 1 / 0)`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT empty_t.id FROM empty_t JOIN u ON u.id = (SELECT 1 / 0)"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT empty_t.id FROM empty_t LEFT JOIN u ON u.id = (SELECT 1 / 0)"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT t.id FROM t JOIN u ON u.id = (SELECT 1 / 0)"
        ),
        Err(Error::DivisionByZero)
    ));
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT t.id FROM t LEFT JOIN u ON u.id = (SELECT 1 / 0)"
        ),
        Err(Error::DivisionByZero)
    ));

    // 2. P1-1: `probe_is_empty` substitutes already-evaluated `WHERE` subqueries so
    // `WHERE id IN (SELECT id FROM empty_u)` short-circuits `SELECT (SELECT 1 / 0)`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT 1 / 0) FROM t WHERE id IN (SELECT id FROM empty_u)"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT (SELECT 1 / 0) FROM t WHERE id IN (SELECT id FROM u)"
        ),
        Err(Error::DivisionByZero)
    ));

    // 3. P0-2: `split_aggregate` defers post-`HAVING` `SELECT`/`ORDER BY` expressions above
    // `HAVING` (`1 / g`, `nextval`, `(SELECT 1 / 0)`).
    // Group `g = 0` is rejected by `HAVING` (`u.g` only has 2 and 4), so `1 / g` and `ORDER BY 1 / g`
    // must NOT fail with DivisionByZero.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, 10 / g FROM t GROUP BY g \
             HAVING EXISTS (SELECT 1 FROM u WHERE u.g = t.g) \
             ORDER BY 10 / g"
        ),
        vec![
            vec![Value::Int32(4), Value::Int32(2)],
            vec![Value::Int32(2), Value::Int32(5)],
        ]
    );
    // Sequence `nextval` advances ONLY for the 2 groups surviving `HAVING` (not for `g = 0`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, nextval('s_hav_r7') FROM t GROUP BY g \
             HAVING EXISTS (SELECT 1 FROM u WHERE u.g = t.g) \
             ORDER BY g"
        )
        .len(),
        2
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('s_hav_r7')"),
        vec![vec![Value::Int64(3)]]
    );
    // When NO group passes correlated `HAVING`, `SELECT (SELECT 1 / 0)` returns 0 rows.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, (SELECT 1 / 0) FROM t GROUP BY g \
             HAVING EXISTS (SELECT 1 FROM u WHERE u.g = t.g + 100)"
        ),
        Vec::<Vec<Value>>::new()
    );

    // 4. P1-2: Left-to-right `AND` short-circuiting across correlated conjuncts in `WHERE`,
    // `INNER JOIN ON`, and `HAVING` (rows with `u.flag = false` and `t.x = 0` must not divide by 0).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT t.id FROM t \
             WHERE (SELECT u.flag FROM u WHERE u.id = t.id) \
               AND (SELECT 1 / t.x FROM u WHERE u.id = t.id) = 1"
        ),
        vec![vec![Value::Int32(2)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT t.id FROM t INNER JOIN u ON u.id = t.id \
               AND (SELECT u2.flag FROM u u2 WHERE u2.id = t.id) \
               AND (SELECT 1 / t.x FROM u u2 WHERE u2.id = t.id) = 1"
        ),
        vec![vec![Value::Int32(2)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g FROM t GROUP BY g \
             HAVING EXISTS (SELECT 1 FROM u WHERE u.g = t.g AND u.flag) \
                AND (SELECT 10 / t.g FROM u WHERE u.g = t.g LIMIT 1) = 5"
        ),
        vec![vec![Value::Int32(2)]]
    );

    // 5. P1-3: Uncorrelated scalar subquery on LHS of correlated `IN` plans and executes cleanly.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT t.id FROM t WHERE (SELECT 2) IN (SELECT u.id FROM u WHERE u.id = t.id)"
        ),
        vec![vec![Value::Int32(2)]]
    );

    // 6. Grouped short-circuit `CASE` and `AND` branches alongside correlated subqueries must not
    // hoist fallible expressions (`100 / g`) unconditionally into `agg.projections`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, \
                    CASE WHEN g <> 0 THEN 100 / g \
                         ELSE (SELECT MAX(x) FROM t t2 WHERE t2.g = t.g) \
                    END \
             FROM t GROUP BY g ORDER BY g"
        ),
        vec![
            vec![Value::Int32(0), Value::Int32(0)],
            vec![Value::Int32(2), Value::Int32(50)],
            vec![Value::Int32(4), Value::Int32(25)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, (g <> 0 AND 100 / g > 30 AND EXISTS (SELECT 1 FROM t t2 WHERE t2.g = t.g)) \
             FROM t GROUP BY g ORDER BY g"
        ),
        vec![
            vec![Value::Int32(0), Value::Bool(false)],
            vec![Value::Int32(2), Value::Bool(true)],
            vec![Value::Int32(4), Value::Bool(false)],
        ]
    );
}

#[test]
fn exec_subq_r9_invariants_window_outer_join_decorrelate_and_lazy_nav_oracle() {
    use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, prepare_sql};

    let engine = Engine::create(Arc::new(SimVfs::new(0x9a09)), EngineConfig::default()).unwrap();

    // 1. P0 #1: Correlated subqueries combined with window functions (single, multiple, grouped,
    //    and with correlated WHERE `wfilt`) must keep `input_scope` in sync with `BoundFrom`.
    execute_sql(
        &engine,
        "CREATE TABLE cw_t (id INT PRIMARY KEY, g INT NOT NULL, v INT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE cw_u (id INT PRIMARY KEY, x INT NOT NULL, y INT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO cw_t VALUES (1, 10, 5), (2, 10, 15), (3, 20, 30)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO cw_u VALUES (1, 1, 100), (2, 1, 200), (3, 3, 300), (4, 10, 50), (5, 20, 75)",
    )
    .unwrap();

    // 1a. 1 correlated subquery + 1 window function (previously returned `rn` for `cnt`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS rn, \
                    (SELECT COUNT(*) FROM cw_u WHERE cw_u.x = cw_t.id) AS cnt \
             FROM cw_t ORDER BY id"
        ),
        vec![
            vec![Value::Int32(1), Value::Int64(1), Value::Int64(2)],
            vec![Value::Int32(2), Value::Int64(2), Value::Int64(0)],
            vec![Value::Int32(3), Value::Int64(3), Value::Int64(1)],
        ]
    );
    // 1b. 2 correlated subqueries + 1 window function (previously panicked out of bounds).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS rn, \
                    (SELECT COUNT(*) FROM cw_u WHERE cw_u.x = cw_t.id) AS cnt, \
                    (SELECT MAX(y) FROM cw_u WHERE cw_u.x = cw_t.id) AS mx \
             FROM cw_t ORDER BY id"
        ),
        vec![
            vec![
                Value::Int32(1),
                Value::Int64(1),
                Value::Int64(2),
                Value::Int32(200),
            ],
            vec![
                Value::Int32(2),
                Value::Int64(2),
                Value::Int64(0),
                Value::Null,
            ],
            vec![
                Value::Int32(3),
                Value::Int64(3),
                Value::Int64(1),
                Value::Int32(300),
            ],
        ]
    );
    // 1c. Correlated WHERE + correlated SELECT + window function (`wfilt` + `apply` + `window`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS rn, \
                    (SELECT MAX(y) FROM cw_u WHERE cw_u.x = cw_t.id) AS mx \
             FROM cw_t \
             WHERE EXISTS (SELECT 1 FROM cw_u WHERE cw_u.x = cw_t.id) \
             ORDER BY id"
        ),
        vec![
            vec![Value::Int32(1), Value::Int64(2), Value::Int32(200)],
            vec![Value::Int32(3), Value::Int64(1), Value::Int32(300)],
        ]
    );
    // 1d. Grouped `split_aggregate` + window function + correlated subquery.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, SUM(v) AS s, \
                    RANK() OVER (ORDER BY SUM(v) DESC) AS rk, \
                    (SELECT MAX(y) FROM cw_u WHERE cw_u.x = cw_t.g) AS mx \
             FROM cw_t GROUP BY g ORDER BY g"
        ),
        vec![
            vec![
                Value::Int32(10),
                Value::Int64(20),
                Value::Int64(2),
                Value::Int32(50),
            ],
            vec![
                Value::Int32(20),
                Value::Int64(30),
                Value::Int64(1),
                Value::Int32(75),
            ],
        ]
    );

    // 2. P0 #2: Correlated `INNER JOIN ON` before `RIGHT JOIN` / `FULL JOIN` must NOT be hoisted
    //    past the outer join (preserving NULL-padded outer rows).
    execute_sql(&engine, "CREATE TABLE oj_a (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE oj_b (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE oj_c (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE oj_d (x INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_a VALUES (1), (2)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_b VALUES (1), (2)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_c VALUES (1), (2), (3)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_d VALUES (2)").unwrap();

    // Only id=2 passes `INNER JOIN oj_b ON ... AND EXISTS(oj_d)`; id=1 and id=3 must survive
    // RIGHT JOIN oj_c with NULL left columns!
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id, c.id \
             FROM oj_a a \
             INNER JOIN oj_b b ON a.id = b.id AND EXISTS (SELECT 1 FROM oj_d d WHERE d.x = a.id) \
             RIGHT JOIN oj_c c ON b.id = c.id \
             ORDER BY c.id"
        ),
        vec![
            vec![Value::Null, Value::Null, Value::Int32(1)],
            vec![Value::Int32(2), Value::Int32(2), Value::Int32(2)],
            vec![Value::Null, Value::Null, Value::Int32(3)],
        ]
    );
    // Same with FULL JOIN (plus an extra surviving left row id=4 not in oj_c).
    execute_sql(&engine, "INSERT INTO oj_a VALUES (4)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_b VALUES (4)").unwrap();
    execute_sql(&engine, "INSERT INTO oj_d VALUES (4)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id, c.id \
             FROM oj_a a \
             INNER JOIN oj_b b ON a.id = b.id AND EXISTS (SELECT 1 FROM oj_d d WHERE d.x = a.id) \
             FULL JOIN oj_c c ON b.id = c.id \
             ORDER BY COALESCE(c.id, a.id)"
        ),
        vec![
            vec![Value::Null, Value::Null, Value::Int32(1)],
            vec![Value::Int32(2), Value::Int32(2), Value::Int32(2)],
            vec![Value::Null, Value::Null, Value::Int32(3)],
            vec![Value::Int32(4), Value::Int32(4), Value::Null],
        ]
    );

    // 3. P1 #1: `decorrelate::semi_join` must not evaluate fallible IN output expressions,
    //    post-correlated fallible inner conjuncts, or guarded LHS expressions before correlation.
    execute_sql(&engine, "CREATE TABLE dc_outer (a INT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE dc_inner (x INT PRIMARY KEY, y INT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO dc_outer VALUES (0), (1)").unwrap();
    execute_sql(&engine, "INSERT INTO dc_inner VALUES (2, 0), (10, 1)").unwrap();

    // 3a. Fallible `IN` projection (`10 / inner.y`) on non-matching row (x=2, y=0).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a FROM dc_outer WHERE a IN (SELECT 10 / y FROM dc_inner WHERE x = dc_outer.a)"
        ),
        Vec::<Vec<Value>>::new()
    );
    // 3b. Fallible inner conjunct after correlated conjunct (`x = dc_outer.a AND 10 / y = 5`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a FROM dc_outer WHERE EXISTS (SELECT 1 FROM dc_inner WHERE x = dc_outer.a AND 10 / y = 5)"
        ),
        Vec::<Vec<Value>>::new()
    );
    // 3c. Guarded fallible LHS (`a <> 0 AND (10 / a) IN (...)`) must not reorder ahead of `a <> 0`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a FROM dc_outer WHERE a <> 0 AND (10 / a) IN (SELECT x FROM dc_inner WHERE y = dc_outer.a)"
        ),
        vec![vec![Value::Int32(1)]]
    );

    // 4. P1 #2: In-memory vs spilled lazy `FIRST_VALUE`/`LAST_VALUE`/`NTH_VALUE` parity on
    //    fallible expressions (`100 / x`), plus volatile `WindowCall` dedup guard.
    execute_sql(
        &engine,
        "CREATE TABLE wf_lazy (id INT PRIMARY KEY, x INT NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "p".repeat(1_024);
    for i in 1..=120_i64 {
        let x = if i == 1 {
            1
        } else if i == 120 {
            2
        } else {
            0
        };
        execute_sql(
            &engine,
            &format!("INSERT INTO wf_lazy VALUES ({i}, {x}, '{pad}-{i:03}')"),
        )
        .unwrap();
    }
    for sql in [
        "SELECT id, FIRST_VALUE(100 / x) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM wf_lazy ORDER BY id",
        "SELECT id, LAST_VALUE(100 / x) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM wf_lazy ORDER BY id",
        "SELECT id, NTH_VALUE(100 / x, 1) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM wf_lazy ORDER BY id",
    ] {
        let in_mem = query_rows(&engine, sql);
        assert_eq!(in_mem.len(), 120);
        // Force spilled partition evaluation under a tight 64 KiB pool and assert exact parity.
        let tight = Arc::new(QueryMemoryPool::new(64 * 1024));
        let st = Arc::new(Statement::new().metered(Some(&tight)));
        let prep = prepare_sql(sql).unwrap();
        let ro = engine.begin_read_only();
        let mut spilled: Vec<Vec<Value>> = Vec::new();
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for r in 0..b.len() {
                        spilled.push(b.columns().iter().map(|c| c.get(r)).collect());
                    }
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("spilled lazy nav failed for `{sql}`: {e:?}"));
        drop(ro);
        assert_eq!(
            spilled, in_mem,
            "in-mem vs spilled parity mismatch for `{sql}`"
        );
        assert_eq!(tight.used(), 0);
    }

    // 4b. Identical volatile `WindowCall`s must not be deduplicated.
    execute_sql(&engine, "CREATE SEQUENCE w_vol_seq START 1").unwrap();
    execute_sql(&engine, "CREATE TABLE w_vol_t (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO w_vol_t VALUES (1)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT SUM(nextval('w_vol_seq')) OVER (), SUM(nextval('w_vol_seq')) OVER () FROM w_vol_t"
        ),
        vec![vec![Value::Int64(1), Value::Int64(2)]]
    );
}

#[test]
fn lazy_init_plan_outer_join_limit_zero_agg_and_streaming_oracle() {
    use rizzdb_query::StreamItem;

    let cfg = EngineConfig {
        stream_batch_rows: 16,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(SimVfs::new(0x5099)), cfg).unwrap();
    execute_sql(&engine, "CREATE TABLE empty_a (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE empty_b (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE live_a (id BIGINT PRIMARY KEY, x BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE live_b (id BIGINT PRIMARY KEY, y BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO live_a VALUES (1, 10), (2, 20)").unwrap();
    execute_sql(&engine, "INSERT INTO live_b VALUES (1, 100), (3, 300)").unwrap();

    let assert_div_zero = |sql: &str| {
        let err =
            execute_sql(&engine, sql).expect_err(&format!("expected division-by-zero for `{sql}`"));
        assert!(
            matches!(err, Error::DivisionByZero),
            "expected DivisionByZero for `{sql}`, got {err:?}"
        );
    };

    // 1. Outer/anti joins where output is non-empty MUST evaluate failing WHERE InitPlans
    //    (fixes non-monotonic probe_is_empty error suppression).
    assert_div_zero(
        "SELECT b.id FROM empty_a a RIGHT JOIN live_b b ON a.id = b.id WHERE (SELECT 1 / 0) = 1",
    );
    assert_div_zero(
        "SELECT b.id FROM empty_a a FULL JOIN live_b b ON a.id = b.id WHERE (SELECT 1 / 0) = 1",
    );
    assert_div_zero(
        "SELECT a.id FROM live_a a \
         WHERE NOT EXISTS (SELECT 1 FROM empty_b b WHERE b.id = a.id) \
           AND (SELECT 1 / 0) = 1",
    );

    // 2. Empty outer / empty join inputs MUST NOT evaluate WHERE or ON InitPlans.
    for empty_ok in [
        "SELECT a.id FROM empty_a a LEFT JOIN live_b b ON a.id = b.id WHERE (SELECT 1 / 0) = 1",
        "SELECT a.id FROM empty_a a LEFT JOIN live_b b ON b.id = (SELECT 1 / 0)",
        "SELECT a.id FROM empty_a a LEFT JOIN live_b b ON a.id = b.id + (SELECT 1 / 0)",
        "SELECT b.id FROM live_a a RIGHT JOIN empty_b b ON a.id = b.id AND (SELECT 1 / 0) = 1",
        "SELECT a.id FROM live_a a INNER JOIN empty_b b ON a.id = b.id AND (SELECT 1 / 0) = 1",
        "SELECT a.id FROM empty_a a WHERE a.id IN (SELECT 1 / 0)",
    ] {
        assert_eq!(
            query_rows(&engine, empty_ok),
            Vec::<Vec<Value>>::new(),
            "expected 0 rows without error for `{empty_ok}`"
        );
    }
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM live_a a LEFT JOIN empty_b b \
             ON a.id = b.id AND (SELECT 1 / 0) = 1 ORDER BY a.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Null],
            vec![Value::Int64(2), Value::Null],
        ]
    );

    // 3. Aggregates, HAVING, GROUP BY, LIMIT 0, and NULL IN (SELECT 1/0).
    assert_div_zero("SELECT COUNT(*), (SELECT 1 / 0) FROM empty_a");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*), (SELECT 1 / 0) FROM empty_a HAVING COUNT(*) > 0"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(&engine, "SELECT SUM((SELECT 1 / 0)) FROM empty_a"),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, (SELECT 1 / 0) FROM empty_a GROUP BY id"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(&engine, "SELECT (SELECT 1 / 0) FROM live_a LIMIT 0"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(&engine, "SELECT (SELECT 1 / 0) LIMIT 0"),
        Vec::<Vec<Value>>::new()
    );
    assert_div_zero("SELECT id FROM live_a LIMIT (SELECT 1 / 0)");
    assert_div_zero("SELECT NULL IN (SELECT 1 / 0)");

    // 4. Nested LATERAL parameter rebinding must not clobber outer InitPlanArena $1 bindings.
    let prep_lat = prepare_sql(
        "SELECT a.id, l.v FROM live_a a \
         CROSS JOIN LATERAL (SELECT $1 + a.id AS v) l \
         WHERE l.v = (SELECT $1 + 1) ORDER BY a.id",
    )
    .unwrap();
    let SqlResult::Query(rs) = prep_lat.execute(&engine, &[Value::Int64(100)]).unwrap() else {
        panic!("expected query result");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1), Value::Int64(101)]]);

    // 5. Streaming + soft_in semi-join fallback under tight QueryMemoryPool (without_free_allowance).
    execute_sql(
        &engine,
        "CREATE TABLE stream_t (id BIGINT PRIMARY KEY, pad TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE rhs_big (id BIGINT PRIMARY KEY, k TEXT)",
    )
    .unwrap();
    let pad = "x".repeat(400);
    let mut ins_stream = String::from("INSERT INTO stream_t VALUES ");
    let mut ins_rhs = String::from("INSERT INTO rhs_big VALUES ");
    for i in 1..=200_i64 {
        if i > 1 {
            ins_stream.push(',');
            ins_rhs.push(',');
        }
        ins_stream.push_str(&format!("({i}, '{pad}_{i:04}')"));
        ins_rhs.push_str(&format!("({i}, '{pad}_{i:04}')"));
    }
    execute_sql(&engine, &ins_stream).unwrap();
    execute_sql(&engine, &ins_rhs).unwrap();

    // 5a. Streaming WithInitPlans must not materialize the whole 80+ KiB output into a spool.
    let stream_pool = QueryMemoryPool::new(24 * 1024);
    let st = Arc::new(
        Statement::new()
            .metered(Some(&stream_pool))
            .without_free_allowance(),
    );
    let prep_stream = prepare_sql("SELECT id, pad, (SELECT 42) FROM stream_t").unwrap();
    let ro = engine.begin_read_only();
    let mut count = 0usize;
    st.run(&ro, || {
        prep_stream.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(b) = item {
                count += b.len();
            }
            Ok(())
        })
    })
    .expect("WithInitPlans must stream without eager full-output spooling");
    drop(ro);
    assert_eq!(count, 200);
    assert_eq!(stream_pool.used(), 0);

    // 5b. Top-level WHERE IN spills cleanly via semi_fallback under a tight pool (24 KiB < ~95 KiB set).
    let semi_pool = QueryMemoryPool::new(24 * 1024);
    let st_semi = Arc::new(
        Statement::new()
            .metered(Some(&semi_pool))
            .without_free_allowance(),
    );
    let prep_semi =
        prepare_sql("SELECT id FROM stream_t WHERE pad IN (SELECT k FROM rhs_big) ORDER BY id")
            .unwrap();
    let ro = engine.begin_read_only();
    let mut got_ids = Vec::new();
    st_semi
        .run(&ro, || {
            prep_semi.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for r in 0..b.len() {
                        got_ids.push(b.columns()[0].get(r));
                    }
                }
                Ok(())
            })
        })
        .expect("soft_in semi_fallback must succeed under tight pool");
    drop(ro);
    assert_eq!(got_ids.len(), 200);
    assert_eq!(semi_pool.used(), 0);
}
