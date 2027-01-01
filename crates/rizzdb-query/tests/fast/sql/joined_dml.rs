//! Integration and bounded-memory spill tests for joined DML (`UPDATE ... FROM`,
//! `DELETE ... USING`, aliased DML) and multi-column `UPDATE SET`.

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_core::profile::{Counter, capture};
use rizzdb_log::SimVfs;
use rizzdb_query::{QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn open_mem_engine() -> Engine {
    let vfs = Arc::new(SimVfs::new(42));
    Engine::create(vfs, EngineConfig::default()).expect("create engine")
}

/// Runs `UPDATE ... FROM` and `DELETE ... USING` over a join large enough to trigger hash-join
/// spilling under a tight `QueryMemoryPool` budget on both `row` and `column` layouts.
#[test]
fn joined_dml_hash_join_spills_under_tight_memory() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE dst (id INT PRIMARY KEY, v INT, pad TEXT){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE src (id INT PRIMARY KEY, delta INT, pad TEXT){with_clause}"),
        )
        .unwrap();

        // Insert 600 rows with 500-byte padding each (~300 KiB per side) so the hash join spills
        // under a 192 KiB pool while joined DML's RowId propagation and dedup remain exact.
        execute_sql(
            &engine,
            "INSERT INTO dst SELECT g, g * 10, repeat('a', 500) FROM generate_series(1, 600) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO src SELECT g, g, repeat('b', 500) FROM generate_series(1, 600) g",
        )
        .unwrap();

        // Tight budget for DELETE ... USING streaming IdSpillBuffer path (no RETURNING, no FKs):
        // 192 KiB is well below the ~600 KiB combined input, forcing hash-join spill.
        let pool_del = QueryMemoryPool::new(192 * 1024);
        let st_del = Arc::new(
            Statement::new()
                .metered(Some(&pool_del))
                .without_free_allowance(),
        );
        let (res, prof) = capture(|| {
            execute_sql_with(
                &engine,
                "DELETE FROM dst d USING src s WHERE d.id = s.id AND s.delta > 500",
                &st_del,
            )
        });
        let affected =
            match res.unwrap_or_else(|e| panic!("DELETE ... USING failed ({layout}): {e}")) {
                SqlResult::Affected(n) => n,
                other => panic!("expected Affected, got {other:?}"),
            };
        assert_eq!(affected, 100, "layout={layout}");
        drop(st_del);
        assert_eq!(
            pool_del.used(),
            0,
            "pool leaked on DELETE ... USING ({layout})"
        );
        assert!(
            prof.counter(Counter::SpillBytes) > 0,
            "expected hash-join or RowId spill under 192 KiB budget ({layout})"
        );

        let remaining = query_rows(&engine, "SELECT COUNT(*), MAX(id) FROM dst");
        assert_eq!(
            remaining,
            vec![vec![Value::Int64(500), Value::Int32(500)]],
            "layout={layout}"
        );

        // UPDATE ... FROM under bounded pool (enough to stage updated rows + spill join).
        let pool_upd = QueryMemoryPool::new(2048 * 1024);
        let st_upd = Arc::new(Statement::new().metered(Some(&pool_upd)));
        let res = execute_sql_with(
            &engine,
            "UPDATE dst d SET v = d.v + s.delta FROM src s WHERE d.id = s.id AND s.delta <= 50",
            &st_upd,
        )
        .unwrap_or_else(|e| panic!("UPDATE ... FROM failed ({layout}): {e}"));
        assert!(matches!(res, SqlResult::Affected(50)), "layout={layout}");
        drop(st_upd);
        assert_eq!(
            pool_upd.used(),
            0,
            "pool leaked on UPDATE ... FROM ({layout})"
        );

        let check = query_rows(&engine, "SELECT SUM(v) FROM dst WHERE id <= 50");
        // Original sum(10*g for 1..=50) = 12750; + sum(g for 1..=50) = 1275 => 14025
        assert_eq!(check, vec![vec![Value::Int64(14025)]], "layout={layout}");
    }
}

/// Verifies `RowId` propagation on keyless tables with duplicate identical rows across both `row`
/// and `column` layouts, including multi-match dedup in `UPDATE ... FROM` and `DELETE ... USING`.
#[test]
fn joined_dml_keyless_duplicates_both_layouts() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE kl (k INT, v INT){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO kl VALUES (1, 10), (1, 10), (2, 20), (2, 20), (3, 30)",
        )
        .unwrap();

        let res = execute_sql(
            &engine,
            "UPDATE kl t SET v = t.v + u.inc \
             FROM (SELECT 1 AS k, 5 AS inc UNION ALL SELECT 1 AS k, 5 AS inc) u \
             WHERE t.k = u.k RETURNING t.k, t.v",
        )
        .unwrap();
        let SqlResult::Query(rs) = res else {
            panic!("expected RETURNING query ({layout})");
        };
        assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int32(1), Value::Int32(15)],
                vec![Value::Int32(1), Value::Int32(15)],
            ],
            "layout={layout}"
        );

        let res = execute_sql(
            &engine,
            "DELETE FROM kl t \
             USING (SELECT 2 AS k UNION ALL SELECT 2 AS k) u \
             WHERE t.k = u.k RETURNING t.k, t.v",
        )
        .unwrap();
        let SqlResult::Query(rs) = res else {
            panic!("expected RETURNING query ({layout})");
        };
        assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int32(2), Value::Int32(20)],
                vec![Value::Int32(2), Value::Int32(20)],
            ],
            "layout={layout}"
        );

        assert_eq!(
            query_rows(&engine, "SELECT k, v FROM kl ORDER BY k, v"),
            vec![
                vec![Value::Int32(1), Value::Int32(15)],
                vec![Value::Int32(1), Value::Int32(15)],
                vec![Value::Int32(3), Value::Int32(30)],
            ],
            "layout={layout}"
        );
    }
}

#[test]
fn update_multi_subquery_union_values_coercion_and_params() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE t_upd (id INT PRIMARY KEY, a INT, d DATE){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t_upd VALUES (1, 10, DATE '2024-01-01')",
        )
        .unwrap();

        // Non-leading UNION ALL branch with incompatible typed expression MUST fail at bind time
        // even when `WHERE false` skips execution.
        let err = execute_sql(
            &engine,
            "UPDATE t_upd SET (a, d) = \
             (SELECT NULL, NULL WHERE false UNION ALL SELECT 'bad_int'::TEXT, 'bad_date'::TEXT) \
             WHERE false",
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::TypeMismatch { .. }),
            "layout={layout}: expected TypeMismatch for UNION ALL TEXT->INT, got {err:?}"
        );

        let err = execute_sql(
            &engine,
            "UPDATE t_upd SET (a, d) = \
             (SELECT NULL, NULL UNION ALL SELECT '{\"k\":1}'::jsonb, DATE '2024-01-01') \
             WHERE false",
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::TypeMismatch { .. }),
            "layout={layout}: expected TypeMismatch for UNION ALL JSONB->INT, got {err:?}"
        );

        // Multi-row VALUES with untyped DATE literals across all branches coerces uniformly.
        execute_sql(
            &engine,
            "UPDATE t_upd SET (d, a) = \
             (VALUES ('2024-05-06', 1), ('2024-07-08', 2) OFFSET 1 LIMIT 1) WHERE id = 1",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT a, d::text FROM t_upd WHERE id = 1"),
            vec![vec![Value::Int32(2), Value::text("2024-07-08")]],
            "layout={layout}"
        );

        // Leading NULL branch + trailing untyped DATE literal branch coerces uniformly.
        execute_sql(
            &engine,
            "UPDATE t_upd SET (d, a) = \
             (SELECT NULL, 1 WHERE false UNION ALL SELECT '2024-09-10', 3) WHERE id = 1",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT a, d::text FROM t_upd WHERE id = 1"),
            vec![vec![Value::Int32(3), Value::text("2024-09-10")]],
            "layout={layout}"
        );

        // Target column types propagate to `$n` params across all UNION ALL branches before
        // defaulting unresolved params to Text.
        let prepared = rizzdb_query::prepare_sql(
            "UPDATE t_upd SET (d, a) = \
             (SELECT $1, $2 UNION ALL SELECT $3, $4 OFFSET 1 LIMIT 1) WHERE id = 1",
        )
        .unwrap();
        let tx = engine.begin_read_only();
        let desc = prepared.describe(&tx).unwrap();
        assert_eq!(
            desc.param_types,
            vec![
                Some(rizzdb_core::DataType::Date),
                Some(rizzdb_core::DataType::Int32),
                Some(rizzdb_core::DataType::Date),
                Some(rizzdb_core::DataType::Int32),
            ],
            "layout={layout}: expected inferred (Date, Int32, Date, Int32) param types"
        );
        drop(tx);
    }
}
