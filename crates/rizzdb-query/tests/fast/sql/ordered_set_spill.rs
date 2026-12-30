//! Bounded-memory spill tests for `PERCENTILE_CONT`, `PERCENTILE_DISC`, and `STDDEV`/`VAR`
//! (`DISTINCT`) aggregates across `row` and `column` layouts (`ADR-0080`).

use std::sync::Arc;

use rizzdb_core::profile::{Counter, capture};
use rizzdb_log::SimVfs;
use rizzdb_query::{QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with};
use rizzdb_txn::{Engine, EngineConfig};

fn open_mem_engine() -> Engine {
    let vfs = Arc::new(SimVfs::new(83));
    Engine::create(vfs, EngineConfig::default()).expect("create engine")
}

fn query_unmetered(engine: &Engine, sql: &str) -> Vec<Vec<rizzdb_core::Value>> {
    match execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}: {e}")) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn percentile_and_stats_spill_under_tight_memory() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE metrics (id INT PRIMARY KEY, grp INT, v DOUBLE PRECISION, label TEXT){with_clause}"
            ),
        )
        .unwrap();

        // 2,000 rows across 200 groups with 160-byte labels so both ungrouped external-sort
        // percentiles and grouped percentiles/distinct stats spill cleanly under a 96 KiB pool.
        execute_sql(
            &engine,
            "INSERT INTO metrics
             SELECT g, g % 200, CAST((g * 37) % 1000 AS DOUBLE PRECISION),
                    lpad(CAST(g AS TEXT), 6, '0') || repeat('a', 150)
             FROM generate_series(1, 2000) g",
        )
        .unwrap();

        // 1. Ungrouped ordered-set spill (external merge sort + O(1)-RAM cursor)
        let sql_ungrouped = "SELECT
                percentile_cont(0.5) WITHIN GROUP (ORDER BY v),
                percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v),
                percentile_disc(0.5) WITHIN GROUP (ORDER BY label),
                percentile_disc(0.5) WITHIN GROUP (ORDER BY v DESC),
                round(stddev_samp(DISTINCT v)::numeric, 6),
                round(var_pop(v)::numeric, 6)
            FROM metrics";
        let expected_u = query_unmetered(&engine, sql_ungrouped);

        let pool_u = QueryMemoryPool::new(96 * 1024);
        let st_u = Arc::new(
            Statement::new()
                .metered(Some(&pool_u))
                .without_free_allowance(),
        );
        let (res_u, prof_u) = capture(|| execute_sql_with(&engine, sql_ungrouped, &st_u));
        let rows_u = match res_u
            .unwrap_or_else(|e| panic!("ungrouped percentile spill failed ({layout}): {e}"))
        {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_u);
        assert_eq!(pool_u.used(), 0, "pool leaked ungrouped ({layout})");
        assert!(
            prof_u.counter(Counter::SpillBytes) > 0,
            "expected ungrouped percentile spill under 96 KiB budget ({layout})"
        );
        assert_eq!(rows_u, expected_u, "ungrouped spill mismatch ({layout})");

        // 2. Grouped ordered-set + distinct stats spill
        let sql_grouped = "SELECT grp,
                percentile_cont(0.5) WITHIN GROUP (ORDER BY v),
                percentile_disc(0.5) WITHIN GROUP (ORDER BY label),
                round(stddev_samp(DISTINCT v)::numeric, 6)
            FROM metrics
            GROUP BY grp
            ORDER BY grp";
        let expected_g = query_unmetered(&engine, sql_grouped);

        let pool_g = QueryMemoryPool::new(96 * 1024);
        let st_g = Arc::new(
            Statement::new()
                .metered(Some(&pool_g))
                .without_free_allowance(),
        );
        let (res_g, prof_g) = capture(|| execute_sql_with(&engine, sql_grouped, &st_g));
        let rows_g = match res_g
            .unwrap_or_else(|e| panic!("grouped percentile spill failed ({layout}): {e}"))
        {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_g);
        assert_eq!(pool_g.used(), 0, "pool leaked grouped ({layout})");
        assert!(
            prof_g.counter(Counter::SpillBytes) > 0,
            "expected grouped percentile spill under 96 KiB budget ({layout})"
        );
        assert_eq!(rows_g, expected_g, "grouped spill mismatch ({layout})");
    }
}
