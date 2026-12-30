//! Integration tests for `LATERAL` derived tables and correlated `FROM` SRFs (`WITH ORDINALITY`):
//! - `EXPLAIN` plan checks: uncorrelated `LATERAL` stays on standard joins (no `LateralJoin` node)
//!   while correlated `LATERAL` / SRFs plan as `LateralJoin (INNER|LEFT)`.
//! - Bounded-memory (`QueryMemoryPool`) and zero-leak checks for `LateralJoin` (both `for_each`
//!   and `run` / spill paths) and `TableFunc` (`MeteredBatchBuilder` + `regexp_matches` pre-decode
//!   reservation) on both `row` (`Lsm`) and `column` storage.
//! - Cancellation checks (`Statement::cancel`) on both `row` and `column` storage.

use std::sync::Arc;

use rizzdb_core::Error;
use rizzdb_log::SimVfs;
use rizzdb_query::{QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with};
use rizzdb_txn::{Engine, EngineConfig};

fn open_engine(seed: u64) -> Engine {
    Engine::create(Arc::new(SimVfs::new(seed)), EngineConfig::default()).expect("create engine")
}

fn explain_text(engine: &Engine, sql: &str) -> String {
    match execute_sql(engine, &format!("EXPLAIN {sql}")).expect("EXPLAIN") {
        SqlResult::Explain(text) => text,
        other => panic!("expected Explain from EXPLAIN, got {other:?}"),
    }
}

#[test]
fn lateral_explain_keeps_uncorrelated_on_standard_join_and_plans_correlated_as_lateral_join() {
    let engine = open_engine(9101);
    execute_sql(&engine, "CREATE TABLE a (id INT PRIMARY KEY, arr INT[])").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE b (id INT PRIMARY KEY, a_id INT, v INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO a VALUES (1, ARRAY[10, 20]), (2, ARRAY[30])",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO b VALUES (1, 1, 100), (2, 2, 200)").unwrap();

    // Uncorrelated LATERAL subquery must NOT produce a LateralJoin node.
    let uncorr_plan = explain_text(
        &engine,
        "SELECT a.id, s.v FROM a JOIN LATERAL (SELECT b.a_id, b.v FROM b) s ON s.a_id = a.id",
    );
    assert!(
        !uncorr_plan.contains("LateralJoin"),
        "uncorrelated LATERAL should stay on standard join, got:\n{uncorr_plan}"
    );

    // Uncorrelated FROM SRF must NOT produce a LateralJoin node.
    let uncorr_srf = explain_text(
        &engine,
        "SELECT a.id, g FROM a JOIN generate_series(1, 2) g ON a.id = g",
    );
    assert!(
        !uncorr_srf.contains("LateralJoin"),
        "uncorrelated SRF should stay on standard join, got:\n{uncorr_srf}"
    );

    // Correlated LATERAL subquery MUST plan as LateralJoin (INNER) / LateralJoin (LEFT).
    let corr_inner = explain_text(
        &engine,
        "SELECT a.id, s.v FROM a CROSS JOIN LATERAL (SELECT b.v FROM b WHERE b.a_id = a.id) s",
    );
    assert!(
        corr_inner.contains("LateralJoin (INNER)"),
        "correlated INNER LATERAL must plan as LateralJoin (INNER), got:\n{corr_inner}"
    );

    let corr_left = explain_text(
        &engine,
        "SELECT a.id, u.v, u.ord FROM a LEFT JOIN unnest(a.arr) WITH ORDINALITY AS u(v, ord) ON true",
    );
    assert!(
        corr_left.contains("LateralJoin (LEFT)"),
        "correlated LEFT JOIN SRF must plan as LateralJoin (LEFT), got:\n{corr_left}"
    );

    // EXPLAIN with PK PointGet, secondary IndexScan, correlated LIMIT, correlated SRF-arg
    // subquery, and correlated ON subquery must succeed with placeholder parameters.
    execute_sql(&engine, "CREATE INDEX idx_b_a_id ON b (a_id)").unwrap();
    for sql in [
        "SELECT a.id, s.v FROM a LEFT JOIN LATERAL (SELECT b.v FROM b WHERE b.id = a.id) s ON true",
        "SELECT a.id, s.v FROM a LEFT JOIN LATERAL (SELECT b.v FROM b WHERE b.a_id = a.id) s ON true",
        "SELECT a.id, s.v FROM a LEFT JOIN LATERAL (SELECT b.v FROM b WHERE b.a_id = a.id ORDER BY b.id LIMIT a.id) s ON true",
        "SELECT a.id, g.x FROM a LEFT JOIN generate_series(1, (SELECT COUNT(*)::int FROM b WHERE b.a_id = a.id)) AS g(x) ON true",
        "SELECT a.id, s.v FROM a LEFT JOIN LATERAL (SELECT b.v FROM b WHERE b.a_id = a.id) s ON EXISTS (SELECT 1 FROM b x WHERE x.id = a.id)",
    ] {
        let plan = explain_text(&engine, sql);
        assert!(
            plan.contains("LateralJoin"),
            "expected LateralJoin in EXPLAIN for {sql}, got:\n{plan}"
        );
    }
}

#[test]
fn lateral_rejects_semi_anti_joins_and_for_update_cleanly() {
    let engine = open_engine(9103);
    execute_sql(&engine, "CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO a VALUES (1), (2)").unwrap();

    for sql in [
        "SELECT a.id FROM a LEFT SEMI JOIN LATERAL (SELECT a.id) s ON true",
        "SELECT a.id FROM a LEFT ANTI JOIN LATERAL (SELECT a.id) s ON true",
        "SELECT a.id FROM a LEFT SEMI JOIN generate_series(1, a.id) g ON true",
        "SELECT a.id FROM a LEFT ANTI JOIN generate_series(1, a.id) g ON true",
    ] {
        let err =
            execute_sql(&engine, sql).expect_err(&format!("expected 42P10 rejection for {sql}"));
        assert!(
            matches!(
                err,
                Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::InvalidColumnReference,
                    ..
                }
            ),
            "expected InvalidColumnReference (42P10) for {sql}, got {err:?}"
        );
    }

    let lock_err = execute_sql(
        &engine,
        "SELECT * FROM a JOIN LATERAL (SELECT a.id + 1 AS x) s ON true FOR UPDATE",
    )
    .expect_err("FOR UPDATE over LATERAL join must be rejected cleanly");
    assert!(
        lock_err
            .to_string()
            .contains("FOR UPDATE/SHARE is currently supported on base-table SELECT queries"),
        "unexpected FOR UPDATE error: {lock_err}"
    );
}

#[test]
fn lateral_subquery_streams_lazily_for_limit_and_exists_early_stop() {
    for layout in ["row", "column"] {
        let engine = open_engine(9104);
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE a (id INT PRIMARY KEY){with_clause}"),
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO a VALUES (1), (2), (3), (4)").unwrap();

        // 1.5M-row inner generate_series inside LATERAL subquery would exceed SERIES_MAX_ROWS
        // (1_000_000) if eagerly spooled; streaming pulls only 1 batch and stops early.
        let res = execute_sql(
            &engine,
            "SELECT a.id, s.x
             FROM (SELECT id FROM a ORDER BY id) a
             CROSS JOIN LATERAL (
                 SELECT g.x FROM generate_series(a.id, a.id + 1500000) AS g(x)
             ) s
             LIMIT 5",
        )
        .unwrap_or_else(|e| panic!("early-stop LIMIT 5 failed ({layout}): {e}"));
        let rows = match res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        assert_eq!(rows.len(), 5, "layout={layout}");

        let exists_res = execute_sql(
            &engine,
            "SELECT EXISTS (
                 SELECT 1 FROM a
                 CROSS JOIN LATERAL (
                     SELECT g FROM generate_series(a.id, a.id + 1500000) g
                 ) s
             )",
        )
        .unwrap_or_else(|e| panic!("early-stop EXISTS failed ({layout}): {e}"));
        let exists_rows = match exists_res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        assert_eq!(
            exists_rows,
            vec![vec![rizzdb_core::Value::Bool(true)]],
            "layout={layout}"
        );

        // 500k wide rows + LIMIT 5 under tight 256 KiB budget must early-stop without spilling.
        let pool = QueryMemoryPool::new(256 * 1024);
        let st = Arc::new(
            Statement::new()
                .metered(Some(&pool))
                .without_free_allowance(),
        );
        let wide_res = execute_sql_with(
            &engine,
            "SELECT a.id, s.x
             FROM a
             CROSS JOIN LATERAL (
                 SELECT g.x, repeat('x', 100) AS pad
                 FROM generate_series(a.id, a.id + 500000) AS g(x)
             ) s
             LIMIT 5",
            &st,
        )
        .unwrap_or_else(|e| panic!("wide early-stop LIMIT 5 failed ({layout}): {e}"));
        let wide_rows = match wide_res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st);
        assert_eq!(wide_rows.len(), 5, "layout={layout}");
        assert_eq!(pool.used(), 0, "pool leaked on wide early-stop ({layout})");
    }
}

#[test]
fn lateral_and_table_func_bounded_memory_and_cancel_on_row_and_column() {
    for layout in ["row", "column"] {
        let engine = open_engine(9102);
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE lat_src (id INT PRIMARY KEY, n INT, payload TEXT, doc JSONB){with_clause}"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE lat_child (id INT PRIMARY KEY, parent_id INT, body TEXT){with_clause}"
            ),
        )
        .unwrap();

        execute_sql(
            &engine,
            "INSERT INTO lat_src
             SELECT g, 5, repeat('a', 300) || CAST(g AS TEXT),
                    ('{\"k1\":\"v1\",\"k2\":\"v2\"}')::jsonb
             FROM generate_series(1, 60) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO lat_child
             SELECT g, ((g - 1) % 60) + 1, repeat('z', 900) || CAST(g AS TEXT)
             FROM generate_series(1, 300) g",
        )
        .unwrap();

        // 1. Correlated LATERAL subquery under tight 96 KiB QueryMemoryPool (~162 KiB intermediate
        //    sorted rows > 96 KiB forces RunSorter spill + MeteredBatchBuilder backpressure while
        //    the LIMIT 10 output fits comfortably; asserts zero pool leak).
        let pool_sub = QueryMemoryPool::new(96 * 1024);
        let st_sub = Arc::new(
            Statement::new()
                .metered(Some(&pool_sub))
                .without_free_allowance(),
        );
        let res = execute_sql_with(
            &engine,
            "SELECT s.id, c.body
             FROM lat_src s
             LEFT JOIN LATERAL (
                 SELECT body FROM lat_child WHERE parent_id = s.id ORDER BY id LIMIT 3
             ) c ON true
             ORDER BY c.body DESC, s.id
             LIMIT 10",
            &st_sub,
        )
        .unwrap_or_else(|e| panic!("bounded LATERAL subquery failed ({layout}): {e}"));
        let rows = match res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_sub);
        assert_eq!(rows.len(), 10, "layout={layout}");
        assert_eq!(
            pool_sub.used(),
            0,
            "pool leaked on LATERAL subquery ({layout})"
        );

        // 2. Correlated SRF under tight 96 KiB budget (~180 KiB sorted rows > 96 KiB forces
        //    spill/backpressure while LIMIT 10 output fits comfortably).
        let pool_srf = QueryMemoryPool::new(96 * 1024);
        let st_srf = Arc::new(
            Statement::new()
                .metered(Some(&pool_srf))
                .without_free_allowance(),
        );
        let res = execute_sql_with(
            &engine,
            "SELECT s.id, s.payload, g.x, g.ord
             FROM lat_src s, generate_series(1, s.n) WITH ORDINALITY AS g(x, ord)
             ORDER BY s.payload DESC, g.ord
             LIMIT 10",
            &st_srf,
        )
        .unwrap_or_else(|e| panic!("bounded correlated SRF failed ({layout}): {e}"));
        let rows = match res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_srf);
        assert_eq!(rows.len(), 10, "layout={layout}");
        assert_eq!(
            pool_srf.used(),
            0,
            "pool leaked on correlated SRF ({layout})"
        );

        // 2b. Correlated TableFunc with 2 wide-result subquery arguments (~108 KiB total memoized
        //     values under tight 64 KiB budget) genuinely triggers full-slice arg_memo eviction
        //     against shared arg_held reservation and verifies pool.used() == 0.
        let pool_two = QueryMemoryPool::new(64 * 1024);
        let st_two = Arc::new(
            Statement::new()
                .metered(Some(&pool_two))
                .without_free_allowance(),
        );
        let res = execute_sql_with(
            &engine,
            "SELECT COUNT(*)
             FROM lat_src s
             LEFT JOIN unnest(ARRAY[
                 (SELECT c.body FROM lat_child c WHERE c.parent_id = s.id ORDER BY c.id ASC LIMIT 1),
                 (SELECT c.body FROM lat_child c WHERE c.parent_id = s.id ORDER BY c.id DESC LIMIT 1)
             ]) AS u(v) ON true",
            &st_two,
        )
        .unwrap_or_else(|e| panic!("2-subquery TableFunc failed ({layout}): {e}"));
        let rows = match res {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_two);
        assert_eq!(
            rows,
            vec![vec![rizzdb_core::Value::Int64(120)]],
            "layout={layout}"
        );
        assert_eq!(
            pool_two.used(),
            0,
            "pool leaked on 2-subquery correlated TableFunc ({layout})"
        );

        // 3. Pre-decode memory reservation in `eval_regexp_matches_values` rejects an oversized
        //    input under a tiny QueryMemoryPool budget cleanly without OOM or pool leak.
        let pool_re = QueryMemoryPool::new(4 * 1024);
        let st_re = Arc::new(
            Statement::new()
                .metered(Some(&pool_re))
                .without_free_allowance(),
        );
        let re_err = execute_sql_with(
            &engine,
            "SELECT m FROM regexp_matches(repeat('ab', 4000), '(a)(b)', 'g') AS m",
            &st_re,
        )
        .expect_err(
            "oversized regexp_matches under 4 KiB budget must fail with MemoryBudgetExceeded",
        );
        drop(st_re);
        assert!(
            matches!(re_err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded for regexp_matches ({layout}), got {re_err:?}"
        );
        assert_eq!(
            pool_re.used(),
            0,
            "pool leaked on regexp_matches OOM ({layout})"
        );

        // 4. Cancellation aborts LateralJoin (subquery and SRF) and TableFunc cleanly.
        for sql in [
            "SELECT s.id, c.body FROM lat_src s CROSS JOIN LATERAL (SELECT body FROM lat_child WHERE parent_id = s.id) c",
            "SELECT s.id, g FROM lat_src s, generate_series(1, s.n) g",
            "SELECT g FROM generate_series(1, 100000) g",
        ] {
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let st_cancel = Arc::new(Statement::new().with_cancel_flag(cancel));
            let err = execute_sql_with(&engine, sql, &st_cancel)
                .expect_err("pre-cancelled statement must fail with QueryCancelled");
            assert!(
                matches!(err, Error::QueryCancelled { .. }),
                "expected QueryCancelled for {sql} ({layout}), got {err:?}"
            );
        }
    }
}
