//! Bounded-memory spill tests for `JSONB_AGG` (plain, `DISTINCT`, `ORDER BY`) and
//! `JSONB_OBJECT_AGG` (`ORDER BY`, duplicate keys last-wins) across `row` and `column` layouts.

use std::sync::Arc;

use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{Json, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with};
use rizzdb_txn::{Engine, EngineConfig};

fn open_mem_engine() -> Engine {
    let vfs = Arc::new(SimVfs::new(77));
    Engine::create(vfs, EngineConfig::default()).expect("create engine")
}

#[test]
fn jsonb_agg_and_object_agg_spill_under_tight_memory() {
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
                "CREATE TABLE items (id INT PRIMARY KEY, grp INT, k TEXT, payload TEXT){with_clause}"
            ),
        )
        .unwrap();

        // 400 groups * 3 rows = 1,200 rows with 200-byte payloads (~240 KiB) so grouped
        // aggregation spills cleanly under a 160 KiB QueryMemoryPool budget.
        execute_sql(
            &engine,
            "INSERT INTO items
             SELECT g, g % 400, 'k' || CAST(g % 2 AS TEXT), repeat('x', 180) || CAST(g AS TEXT)
             FROM generate_series(1, 1200) g",
        )
        .unwrap();

        // 1. JSONB_AGG(DISTINCT ... ORDER BY ...) spilling under 160 KiB budget
        let pool_agg = QueryMemoryPool::new(160 * 1024);
        let st_agg = Arc::new(
            Statement::new()
                .metered(Some(&pool_agg))
                .without_free_allowance(),
        );
        let sql_agg = "SELECT grp, jsonb_agg(DISTINCT k ORDER BY k DESC), jsonb_agg(id ORDER BY id) \
                       FROM items GROUP BY grp ORDER BY grp";
        let (res, prof) = capture(|| execute_sql_with(&engine, sql_agg, &st_agg));
        let rows = match res.unwrap_or_else(|e| panic!("JSONB_AGG spill failed ({layout}): {e}")) {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_agg);
        assert_eq!(pool_agg.used(), 0, "pool leaked on JSONB_AGG ({layout})");
        assert!(
            prof.counter(Counter::SpillBytes) > 0,
            "expected JSONB_AGG spill under 160 KiB budget ({layout})"
        );
        assert_eq!(rows.len(), 400, "layout={layout}");
        // Group 1 has ids 1, 401, 801 (all odd -> k='k1').
        assert_eq!(rows[1][0], Value::Int32(1));
        assert_eq!(rows[1][1], Value::Json(Json::parse(r#"["k1"]"#).unwrap()));
        assert_eq!(
            rows[1][2],
            Value::Json(Json::parse("[1, 401, 801]").unwrap())
        );

        // 2. JSONB_OBJECT_AGG(k, id ORDER BY id) spilling under 160 KiB budget (last-wins)
        let pool_obj = QueryMemoryPool::new(160 * 1024);
        let st_obj = Arc::new(
            Statement::new()
                .metered(Some(&pool_obj))
                .without_free_allowance(),
        );
        let sql_obj = "SELECT grp, jsonb_object_agg(k, id ORDER BY id), \
                              jsonb_object_agg(k, payload ORDER BY id) \
                       FROM items GROUP BY grp ORDER BY grp";
        let (res_obj, prof_obj) = capture(|| execute_sql_with(&engine, sql_obj, &st_obj));
        let rows_obj = match res_obj
            .unwrap_or_else(|e| panic!("JSONB_OBJECT_AGG spill failed ({layout}): {e}"))
        {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        drop(st_obj);
        assert_eq!(
            pool_obj.used(),
            0,
            "pool leaked on JSONB_OBJECT_AGG ({layout})"
        );
        assert!(
            prof_obj.counter(Counter::SpillBytes) > 0,
            "expected JSONB_OBJECT_AGG spill under 160 KiB budget ({layout})"
        );
        assert_eq!(rows_obj.len(), 400, "layout={layout}");
        // Group 1 has k='k1' for ids 1, 401, 801 -> last-wins under ORDER BY id is 801.
        assert_eq!(
            rows_obj[1][1],
            Value::Json(Json::parse(r#"{"k1": 801}"#).unwrap())
        );
        // Group 0 has ids 400, 800, 1200 (all even -> k='k0') -> last-wins is 1200.
        assert_eq!(
            rows_obj[0][1],
            Value::Json(Json::parse(r#"{"k0": 1200}"#).unwrap())
        );
    }
}
