//! SQL full-text search predicates (`fts_match`, `MATCH ... AGAINST`) and `bm25()` ranking tests.

use std::sync::Arc;

use rizzdb_core::{DataType, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn setup_docs() -> Engine {
    let engine = Engine::create(Arc::new(SimVfs::new(4201)), EngineConfig::default())
        .expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE docs (
            id BIGINT PRIMARY KEY,
            category TEXT NOT NULL,
            price BIGINT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL
        )",
    )
    .expect("create docs table");
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_docs_fts ON docs (title, body)",
    )
    .expect("create fulltext index");
    execute_sql(
        &engine,
        "INSERT INTO docs VALUES
            (1, 'laptop', 1200, 'NordTech OLED Ultrabook', 'Lightweight titanium laptop with OLED screen'),
            (2, 'laptop', 1800, 'Pro Workstation Laptop', 'Heavy duty laptop for pro editing and rendering'),
            (3, 'monitor', 700, 'OLED 4K Studio Monitor', 'Bright OLED monitor with color accuracy'),
            (4, 'audio', 250, 'Wireless Noise Cancelling Headphones', 'Over-ear wireless audio with long battery'),
            (5, 'laptop', 950, 'Budget Student Laptop', 'Reliable everyday laptop for college'),
            (6, 'tablet', 600, 'Pro Slate Tablet', 'Compact slate with stylus for notes')",
    )
    .expect("seed docs rows");
    engine
}

#[test]
fn sql_fts_match_and_bm25_topk_forms_and_parity() {
    let engine = setup_docs();

    // 1-arg fts_match (auto-resolves single FULLTEXT index) + 0-arg bm25().
    let rows_auto = query_rows(
        &engine,
        "SELECT id, bm25() AS score FROM docs WHERE fts_match('oled') ORDER BY bm25() DESC LIMIT 5",
    );
    assert_eq!(rows_auto.len(), 2);
    let ids_auto: Vec<i64> = rows_auto
        .iter()
        .map(|r| match r[0] {
            Value::Int64(id) => id,
            _ => panic!("expected Int64 id"),
        })
        .collect();
    assert!(ids_auto.contains(&1) && ids_auto.contains(&3));
    let s0 = match rows_auto[0][1] {
        Value::Float64(f) => f.get(),
        _ => panic!("expected Float64 score"),
    };
    let s1 = match rows_auto[1][1] {
        Value::Float64(f) => f.get(),
        _ => panic!("expected Float64 score"),
    };
    assert!(
        s0 >= s1 && s1 > 0.0,
        "scores must be descending positive: {s0}, {s1}"
    );

    // 2-arg fts_match('idx_docs_fts', 'oled') + 2-arg bm25('idx_docs_fts', 'oled') + alias ORDER BY.
    let rows_named = query_rows(
        &engine,
        "SELECT id, bm25('idx_docs_fts', 'oled') AS score
         FROM docs
         WHERE fts_match('idx_docs_fts', 'oled')
         ORDER BY score DESC
         LIMIT 5",
    );
    assert_eq!(rows_named, rows_auto);

    // MATCH (title, body) AGAINST ('oled') + ordinal ORDER BY 2 DESC.
    let rows_match_against = query_rows(
        &engine,
        "SELECT id, bm25('oled') AS score
         FROM docs
         WHERE MATCH (title, body) AGAINST ('oled')
         ORDER BY 2 DESC
         LIMIT 5",
    );
    assert_eq!(rows_match_against, rows_auto);

    // Parity against direct Txn::fts_rank_scored.
    let ro = engine.begin_read_only();
    let tid = ro.table("docs").unwrap();
    let direct = ro.fts_rank_scored("idx_docs_fts", "oled", None, 5).unwrap();
    let direct_rids: Vec<_> = direct.iter().map(|(rid, _)| *rid).collect();
    let batch = rizzdb_query::Reader::fetch_rows_columns(
        &ro,
        tid,
        &direct_rids,
        &[rizzdb_core::ColumnId::new(0)],
    )
    .unwrap();
    let direct_ids: Vec<i64> = (0..batch.len())
        .map(|i| match batch.columns[0].get(i) {
            Value::Int64(id) => id,
            _ => panic!("expected Int64"),
        })
        .collect();
    assert_eq!(ids_auto, direct_ids);

    // LIMIT + OFFSET pagination on top-K fast path.
    let page2 = query_rows(
        &engine,
        "SELECT id FROM docs WHERE fts_match('oled') ORDER BY bm25() DESC LIMIT 1 OFFSET 1",
    );
    assert_eq!(page2, vec![vec![Value::Int64(ids_auto[1])]]);

    // Exact-first vs explicit `*` prefix and automaton typo match through SQL.
    let typo_rows = query_rows(
        &engine,
        "SELECT id FROM docs WHERE fts_match('ultrabok') ORDER BY bm25() DESC LIMIT 5",
    );
    assert_eq!(typo_rows, vec![vec![Value::Int64(1)]]);

    let prefix_rows = query_rows(
        &engine,
        "SELECT id FROM docs WHERE fts_match('ultra*') ORDER BY id ASC",
    );
    assert_eq!(prefix_rows, vec![vec![Value::Int64(1)]]);
}

#[test]
fn sql_fts_residual_filters_aggregates_distinct_null_and_explain() {
    let engine = setup_docs();

    // Residual WHERE filter combined with FTS + bm25 ordering.
    let filtered = query_rows(
        &engine,
        "SELECT id, category FROM docs
         WHERE fts_match('laptop') AND price < 1500
         ORDER BY bm25() DESC, id ASC",
    );
    let filtered_ids: Vec<i64> = filtered
        .iter()
        .map(|r| match r[0] {
            Value::Int64(id) => id,
            _ => panic!("expected Int64"),
        })
        .collect();
    assert_eq!(filtered_ids.len(), 2);
    assert!(filtered_ids.contains(&1) && filtered_ids.contains(&5));

    // GROUP BY + COUNT(*) + AVG(bm25()) + HAVING over FTS match set.
    let grouped = query_rows(
        &engine,
        "SELECT category, COUNT(*) AS cnt, AVG(bm25()) AS avg_score
         FROM docs
         WHERE fts_match('pro')
         GROUP BY category
         HAVING COUNT(*) >= 1
         ORDER BY category ASC",
    );
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0][0], Value::text("laptop"));
    assert_eq!(grouped[0][1], Value::Int64(1));
    assert_eq!(grouped[1][0], Value::text("tablet"));
    assert_eq!(grouped[1][1], Value::Int64(1));

    // DISTINCT category over FTS matches.
    let distinct = query_rows(
        &engine,
        "SELECT DISTINCT category FROM docs WHERE fts_match('oled') ORDER BY category ASC",
    );
    assert_eq!(
        distinct,
        vec![vec![Value::text("laptop")], vec![Value::text("monitor")]]
    );

    // NULL query evaluates to no matches with preserved Float64 metadata for bm25().
    let null_res = match execute_sql(
        &engine,
        "SELECT id, bm25() AS score FROM docs WHERE fts_match(NULL) ORDER BY bm25() DESC LIMIT 5",
    )
    .unwrap()
    {
        SqlResult::Query(rs) => rs,
        other => panic!("expected Query, got {other:?}"),
    };
    assert_eq!(null_res.row_count(), 0);
    assert_eq!(null_res.columns()[1].1, DataType::Float64);

    // EXPLAIN shows FtsIndexScan top_k for pure top-K BM25 and plain FtsIndexScan for residual filters.
    let explain_topk = match execute_sql(
        &engine,
        "EXPLAIN SELECT id, bm25() AS score FROM docs WHERE fts_match('oled') ORDER BY bm25() DESC LIMIT 5",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        explain_topk.contains("FtsIndexScan") && explain_topk.contains("top_k=5"),
        "expected FtsIndexScan top_k=5 in plan: {explain_topk}"
    );

    let explain_scan = match execute_sql(
        &engine,
        "EXPLAIN SELECT id FROM docs WHERE fts_match('laptop') AND price < 1500",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        explain_scan.contains("FtsIndexScan") && !explain_scan.contains("top_k="),
        "expected non-top_k FtsIndexScan in plan: {explain_scan}"
    );

    // EXPLAIN ANALYZE records the FTS plan and row count.
    let analyze = match execute_sql(
        &engine,
        "EXPLAIN ANALYZE SELECT id, bm25() FROM docs WHERE fts_match('oled') ORDER BY bm25() DESC LIMIT 5",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        analyze.contains("FtsIndexScan") && analyze.contains("top_k=5"),
        "expected FtsIndexScan top_k=5: {analyze}"
    );
    assert!(analyze.contains("Rows: 2"), "expected Rows: 2: {analyze}");
}

#[test]
fn sql_fts_prepared_params_describe_and_errors() {
    let engine = setup_docs();

    // PreparedSql::describe infers $1 as Text and bm25() as Float64.
    let prep = prepare_sql(
        "SELECT id, title, bm25() AS score
         FROM docs
         WHERE MATCH (title, body) AGAINST ($1)
         ORDER BY bm25() DESC
         LIMIT 3",
    )
    .unwrap();
    assert_eq!(prep.param_count(), 1);
    let ro = engine.begin_read_only();
    let desc = prep.describe(&ro).unwrap();
    assert_eq!(desc.param_types, vec![Some(DataType::Text)]);
    assert_eq!(
        desc.columns,
        Some(vec![
            ("id".to_owned(), DataType::Int64),
            ("title".to_owned(), DataType::Text),
            ("score".to_owned(), DataType::Float64),
        ])
    );

    let rs = prep.query(&ro, &[Value::text("headphones")]).unwrap();
    let rows = rs.to_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::Int64(4));

    // Error: unknown column in MATCH (...).
    assert!(
        execute_sql(
            &engine,
            "SELECT id FROM docs WHERE MATCH (nonexistent) AGAINST ('oled')"
        )
        .is_err()
    );

    // Error: 0-arg bm25() without an FTS predicate in WHERE.
    assert!(execute_sql(&engine, "SELECT id, bm25() FROM docs").is_err());

    // Error: table with no FULLTEXT index.
    execute_sql(
        &engine,
        "CREATE TABLE plain (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .unwrap();
    assert!(execute_sql(&engine, "SELECT id FROM plain WHERE fts_match('hello')").is_err());

    // Error: multiple FULLTEXT indexes require explicit index name in 1-arg fts_match.
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_docs_title ON docs (title)",
    )
    .unwrap();
    assert!(execute_sql(&engine, "SELECT id FROM docs WHERE fts_match('oled')").is_err());
    // Explicit index name and MATCH (title) AGAINST (...) disambiguate cleanly.
    let by_name = query_rows(
        &engine,
        "SELECT id FROM docs WHERE fts_match('idx_docs_title', 'oled') ORDER BY id ASC",
    );
    assert_eq!(by_name, vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]);
    let by_cols = query_rows(
        &engine,
        "SELECT id FROM docs WHERE MATCH (title) AGAINST ('oled') ORDER BY id ASC",
    );
    assert_eq!(by_cols, by_name);
}
