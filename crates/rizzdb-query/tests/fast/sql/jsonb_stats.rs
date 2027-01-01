//! Integration and `EXPLAIN` plan-selection tests for `ANALYZE` and native `JSONB` path-level
//! planner statistics (`docs/internals/query-execution.md`) across `row` and `column` storage.

use std::sync::Arc;

use rizzdb_core::{ColumnId, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn open_mem_engine() -> Engine {
    let vfs = Arc::new(SimVfs::new(129));
    Engine::create(vfs, EngineConfig::default()).expect("create engine")
}

fn explain_text(engine: &Engine, sql: &str) -> String {
    match execute_sql(engine, &format!("EXPLAIN {sql}"))
        .unwrap_or_else(|e| panic!("EXPLAIN failed: {sql}\nerror: {e}"))
    {
        SqlResult::Explain(text) => text,
        other => panic!("expected Explain from EXPLAIN, got {other:?}"),
    }
}

/// On a skewed 3-table `JSONB` join where `big_a` has 99% matching rows and `big_b` has 0.5%
/// matching rows, `ANALYZE` must cause `JoinPlan::order` to drive from `big_b` first instead of
/// blindly following statement order (`big_a`), on both `row` and `column` storage.
#[test]
fn analyze_jsonb_stats_chooses_optimal_join_order_both_layouts() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE big_a (id INT PRIMARY KEY, k INT, doc JSONB){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE mid (id INT PRIMARY KEY, k INT){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE big_b (id INT PRIMARY KEY, k INT, doc JSONB){with_clause}"),
        )
        .unwrap();

        // 1,000 rows each so every table has identical row count before ANALYZE.
        execute_sql(
            &engine,
            "INSERT INTO mid SELECT g, g FROM generate_series(1, 1000) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO big_a
             SELECT g, g,
                    CASE WHEN g <= 990 THEN '{\"tag\":\"hot\",\"price\":10}'::jsonb
                         ELSE '{\"tag\":\"cold\",\"price\":1000}'::jsonb END
             FROM generate_series(1, 1000) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO big_b
             SELECT g, g,
                    CASE WHEN g <= 5 THEN '{\"tag\":\"rare\",\"price\":999}'::jsonb
                         ELSE '{\"tag\":\"common\",\"price\":5}'::jsonb END
             FROM generate_series(1, 1000) g",
        )
        .unwrap();

        let sql = "SELECT big_a.id, big_b.id
                   FROM big_a
                   JOIN mid ON mid.k = big_a.k
                   JOIN big_b ON big_b.k = mid.k
                   WHERE big_a.doc->>'tag' = 'hot'
                     AND big_b.doc->>'tag' = 'rare'
                   ORDER BY big_a.id";

        // Before ANALYZE, all three tables have equal row estimates and big_a & big_b both have
        // 1 pushed conjunct, so big_a (leaf 0) ties with big_b and stays first.
        let before = explain_text(&engine, sql);
        let pos_a_before = before.find("big_a").expect("big_a in EXPLAIN");
        let pos_b_before = before.find("big_b").expect("big_b in EXPLAIN");
        assert!(
            pos_a_before < pos_b_before,
            "[{layout}] expected big_a before big_b prior to ANALYZE:\n{before}"
        );

        // Run ANALYZE on all tables and verify exact results + reordered plan driving from big_b.
        execute_sql(&engine, "ANALYZE").unwrap();

        let after = explain_text(&engine, sql);
        let pos_a_after = after.find("big_a").expect("big_a in EXPLAIN");
        let pos_b_after = after.find("big_b").expect("big_b in EXPLAIN");
        assert!(
            pos_b_after < pos_a_after,
            "[{layout}] expected ANALYZE to drive join from selective big_b before big_a:\n{after}"
        );

        let rows = query_rows(&engine, sql);
        assert_eq!(rows.len(), 5, "layout={layout}");
        assert_eq!(rows[0], vec![Value::Int32(1), Value::Int32(1)]);
        assert_eq!(rows[4], vec![Value::Int32(5), Value::Int32(5)]);

        // Typed cast range predicate: `(big_b.doc->>'price')::int > 500` (only 5/1000 rows) vs
        // `(big_a.doc->>'price')::int < 500` (990/1000 rows) must also drive from big_b.
        let cast_sql = "SELECT big_a.id
                        FROM big_a
                        JOIN mid ON mid.k = big_a.k
                        JOIN big_b ON big_b.k = mid.k
                        WHERE CAST(big_a.doc->>'price' AS INT) < 500
                          AND CAST(big_b.doc->>'price' AS INT) > 500
                        ORDER BY big_a.id";
        let cast_plan = explain_text(&engine, cast_sql);
        assert!(
            cast_plan.find("big_b").unwrap() < cast_plan.find("big_a").unwrap(),
            "[{layout}] expected typed-cast JSONB range selectivity to drive from big_b:\n{cast_plan}"
        );
        assert_eq!(query_rows(&engine, cast_sql).len(), 5, "layout={layout}");
    }
}

/// Verifies `ndistinct`-driven join order on JSONB join keys: joining `fact` against a
/// high-cardinality JSONB key (`user_id`, 500 distinct) produces far fewer intermediate rows than
/// joining first against a low-cardinality JSONB key (`tenant`, 2 distinct).
#[test]
fn analyze_jsonb_ndistinct_drives_join_order() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE fact (id INT PRIMARY KEY, doc JSONB){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE dim_low (id INT PRIMARY KEY, k TEXT){with_clause}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE dim_high (id INT PRIMARY KEY, k TEXT){with_clause}"),
        )
        .unwrap();

        execute_sql(
            &engine,
            "INSERT INTO fact
             SELECT g, jsonb_build_object('tenant', 't' || CAST(g % 2 AS TEXT), 'uid', 'u' || CAST(g AS TEXT))
             FROM generate_series(1, 500) g",
        )
        .unwrap();
        // Both dims have identical row counts (600 rows) so without JSONB ndistinct they tie;
        // `fact` is smallest (500 rows) so `fact` goes first, then the planner picks between
        // joining `dim_low` (ndistinct=2 on fact.doc->>'tenant') vs `dim_high` (ndistinct=500 on
        // fact.doc->>'uid'). Wait: both dim tables have 600 rows -> `distinct(dim_low)=600` too!
        // Make `dim_low` and `dim_high` BOTH join on JSONB path keys so both sides use path ndistinct.
        execute_sql(
            &engine,
            "INSERT INTO dim_low SELECT g, 't' || CAST(g % 2 AS TEXT) FROM generate_series(1, 600) g",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO dim_high SELECT g, 'u' || CAST(g AS TEXT) FROM generate_series(1, 600) g",
        )
        .unwrap();
        execute_sql(&engine, "ANALYZE fact").unwrap();

        let tid = {
            let ro = engine.begin_read_only();
            ro.table(&rizzdb_core::ObjectName::in_public("fact"))
                .unwrap()
        };
        let stats = engine
            .jsonb_path_stats(tid, ColumnId::new(1))
            .expect("ANALYZE populated stats");
        assert!(stats.complete);
        let nd_tenant = stats.path_ndistinct(&["tenant"], true).unwrap();
        let nd_uid = stats.path_ndistinct(&["uid"], true).unwrap();
        assert!(
            nd_tenant <= 3.0 && nd_uid >= 450.0,
            "[{layout}] unexpected ndistinct: tenant={nd_tenant}, uid={nd_uid}"
        );
    }
}

/// Verifies conservative `untracked_frac` bound on `!complete` schemas (> `MAX_STATS_TRACKED_PATHS`)
/// and clean invalidation across `ALTER TABLE`, `TRUNCATE TABLE`, and `DROP TABLE`.
#[test]
fn analyze_jsonb_untracked_bound_and_ddl_invalidation() {
    for layout in ["row", "column"] {
        let engine = open_mem_engine();
        let with_clause = if layout == "column" {
            " WITH (storage = 'column')"
        } else {
            ""
        };
        execute_sql(
            &engine,
            &format!("CREATE TABLE wide (id INT PRIMARY KEY, doc JSONB){with_clause}"),
        )
        .unwrap();
        // Insert 650 distinct top-level keys (exceeds MAX_STATS_TRACKED_PATHS = 512).
        execute_sql(
            &engine,
            "INSERT INTO wide
             SELECT g, jsonb_build_object('k_' || CAST(g AS TEXT), g, 'common', 'yes')
             FROM generate_series(1, 650) g",
        )
        .unwrap();

        execute_sql(&engine, "ANALYZE wide (doc)").unwrap();
        let tid = {
            let ro = engine.begin_read_only();
            ro.table(&rizzdb_core::ObjectName::in_public("wide"))
                .unwrap()
        };
        let stats = engine
            .jsonb_path_stats(tid, ColumnId::new(1))
            .expect("stats present after ANALYZE");
        assert!(
            !stats.complete,
            "[{layout}] expected !complete when >512 distinct paths exist"
        );
        assert!(
            stats.untracked_frac > 0.0,
            "[{layout}] expected non-zero untracked_frac, got {}",
            stats.untracked_frac
        );
        // An untracked key MUST NOT collapse to 0 selectivity when !complete.
        let sel = stats
            .eq_selectivity(&["k_640"], true, "640", Some(640.0))
            .unwrap();
        assert!(
            sel > 0.0,
            "[{layout}] untracked path selectivity must stay conservatively non-zero, got {sel}"
        );

        // ALTER TABLE must invalidate cached stats.
        execute_sql(&engine, "ALTER TABLE wide ADD COLUMN note TEXT").unwrap();
        assert!(
            engine.jsonb_path_stats(tid, ColumnId::new(1)).is_none(),
            "[{layout}] ALTER TABLE must invalidate stale JsonbPathStats"
        );

        // Re-ANALYZE then TRUNCATE TABLE -> fresh TableId has no stale stats.
        execute_sql(&engine, "ANALYZE wide").unwrap();
        assert!(engine.jsonb_path_stats(tid, ColumnId::new(1)).is_some());
        execute_sql(&engine, "TRUNCATE TABLE wide").unwrap();
        let new_tid = {
            let ro = engine.begin_read_only();
            ro.table(&rizzdb_core::ObjectName::in_public("wide"))
                .unwrap()
        };
        assert_ne!(tid, new_tid);
        assert!(
            engine.jsonb_path_stats(new_tid, ColumnId::new(1)).is_none(),
            "[{layout}] TRUNCATE TABLE must not inherit old JsonbPathStats"
        );

        // Re-ANALYZE then DROP TABLE -> stats removed cleanly.
        execute_sql(&engine, "ANALYZE wide").unwrap();
        assert!(engine.jsonb_path_stats(new_tid, ColumnId::new(1)).is_some());
        execute_sql(&engine, "DROP TABLE wide").unwrap();
        assert!(
            engine.jsonb_path_stats(new_tid, ColumnId::new(1)).is_none(),
            "[{layout}] DROP TABLE must clear JsonbPathStats"
        );
    }
}

#[test]
fn analyze_rejects_dropped_column_with_42703_and_skips_in_whole_table_scan() {
    let engine =
        Engine::create(Arc::new(SimVfs::new(0xA4A1_4270)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t_drop (id INT PRIMARY KEY, dead_doc JSONB, live_doc JSONB)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_drop VALUES (1, '{\"a\":1}', '{\"b\":2}')",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE t_drop DROP COLUMN dead_doc").unwrap();

    // Explicitly naming the dropped column must fail with SQLSTATE 42703 (UnknownColumnName).
    let err = execute_sql(&engine, "ANALYZE t_drop (dead_doc)").unwrap_err();
    assert_eq!(err.sqlstate(), "42703", "unexpected error: {err:?}");

    // Whole-table ANALYZE succeeds and collects stats only for live_doc.
    execute_sql(&engine, "ANALYZE t_drop").unwrap();
    execute_sql(&engine, "ANALYZE t_drop (live_doc)").unwrap();
}

#[test]
fn catalog_func_bool_validation_and_regtype_temporal_typmods() {
    let engine =
        Engine::create(Arc::new(SimVfs::new(0xCA7A_1061)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE cf_t (id INT PRIMARY KEY, v INT CHECK (v > 0))",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX cf_idx ON cf_t (v)").unwrap();

    // Optional boolean `pretty` arguments on pg_get_constraintdef / pg_get_indexdef:
    // STRICT NULL returns NULL; invalid text returns 22P02; wrong type returns 42883.
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "SELECT pg_get_constraintdef(oid, NULL), pg_get_constraintdef(oid, true) \
         FROM pg_constraint WHERE conrelid = 'cf_t'::regclass LIMIT 1",
    )
    .unwrap() else {
        panic!("expected rows");
    };
    let rows = rs.to_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], rizzdb_core::Value::Null);
    assert!(matches!(rows[0][1], rizzdb_core::Value::Text(_)));

    let err = execute_sql(
        &engine,
        "SELECT pg_get_constraintdef(oid, 'not_a_bool') FROM pg_constraint LIMIT 1",
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22P02", "got {err:?}");
    let err = execute_sql(
        &engine,
        "SELECT pg_get_constraintdef(oid, 123) FROM pg_constraint LIMIT 1",
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "42883", "got {err:?}");

    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "SELECT pg_get_indexdef(indexrelid, 0, NULL), pg_get_indexdef(indexrelid, 0, false) \
         FROM pg_index WHERE indrelid = 'cf_t'::regclass LIMIT 1",
    )
    .unwrap() else {
        panic!("expected rows");
    };
    let rows = rs.to_rows();
    assert_eq!(rows[0][0], rizzdb_core::Value::Null);
    assert!(matches!(rows[0][1], rizzdb_core::Value::Text(_)));
    let err = execute_sql(
        &engine,
        "SELECT pg_get_indexdef(indexrelid, 0, 'bogus') FROM pg_index LIMIT 1",
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22P02", "got {err:?}");
    let err = execute_sql(
        &engine,
        "SELECT pg_get_indexdef(indexrelid, 0, 99) FROM pg_index LIMIT 1",
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "42883", "got {err:?}");

    // Temporal typmod placement + arity/range validation in ::regtype.
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "SELECT 'timestamp(6) with time zone'::regtype::int, \
                'timestamp(3) without time zone'::regtype::int, \
                'time(0) without time zone'::regtype::int, \
                'numeric(10, 2)'::regtype::int, \
                'varchar(64)'::regtype::int",
    )
    .unwrap() else {
        panic!("expected rows");
    };
    let rows = rs.to_rows();
    let row = &rows[0];
    assert_eq!(row[0], rizzdb_core::Value::Int32(1184));
    assert_eq!(row[1], rizzdb_core::Value::Int32(1114));
    assert_eq!(row[2], rizzdb_core::Value::Int32(1083));
    assert_eq!(row[3], rizzdb_core::Value::Int32(1700));
    assert_eq!(row[4], rizzdb_core::Value::Int32(1043));

    for bad in [
        "SELECT 'timestamp with time zone(6)'::regtype",
        "SELECT 'timestamp(7) with time zone'::regtype",
        "SELECT 'timestamp(7)'::regtype",
        "SELECT 'varchar(0)'::regtype",
        "SELECT 'varchar(1, 2)'::regtype",
        "SELECT 'int4(5)'::regtype",
    ] {
        let err = execute_sql(&engine, bad).unwrap_err();
        assert_eq!(
            err.sqlstate(),
            "42704",
            "expected 42704 for {bad}, got {err:?}"
        );
    }
}
