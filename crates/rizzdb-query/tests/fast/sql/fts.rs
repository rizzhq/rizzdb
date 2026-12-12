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

#[test]
fn sql_fts_topk_projected_boolean_and_mvcc_own_writes() {
    use rizzdb_core::{Error, Row};
    use rizzdb_query::execute_sql_in_txn;
    use std::time::Duration;

    let engine = setup_docs();

    // 1. Top-K fast path with a second projected fts_match() predicate must NOT flip true -> false.
    let projected = query_rows(
        &engine,
        "SELECT id, fts_match('oled') AS has_oled
         FROM docs
         WHERE fts_match('laptop')
         ORDER BY bm25() DESC
         LIMIT 3",
    );
    assert_eq!(projected.len(), 3);
    let row1 = projected
        .iter()
        .find(|r| r[0] == Value::Int64(1))
        .expect("doc 1 (NordTech OLED Ultrabook) must be in laptop hits");
    assert_eq!(
        row1[1],
        Value::Bool(true),
        "projected fts_match('oled') must be true for doc 1"
    );
    let row2 = projected
        .iter()
        .find(|r| r[0] == Value::Int64(2))
        .expect("doc 2 must be in laptop hits");
    assert_eq!(row2[1], Value::Bool(false));

    // Also test LIMIT 1 when the top-ranked laptop doc itself matches 'oled'.
    execute_sql(
        &engine,
        "UPDATE docs SET title = 'Laptop OLED' WHERE id = 1",
    )
    .unwrap();
    let top1 = query_rows(
        &engine,
        "SELECT id, fts_match('oled') AS has_oled
         FROM docs
         WHERE fts_match('laptop')
         ORDER BY bm25() DESC
         LIMIT 1",
    );
    assert_eq!(top1, vec![vec![Value::Int64(1), Value::Bool(true)]]);

    // 2. Snapshot isolation: capture baseline BM25 scores and membership inside an open txn,
    //    then mutate the table concurrently from outside.
    let mut tx = engine.begin();
    let baseline = tx.fts_search("idx_docs_fts", "laptop", None, 2).unwrap();
    let baseline_scores: Vec<(i64, f32)> = baseline
        .rows
        .iter()
        .map(|(s, r)| {
            let id = match r.values()[0] {
                Value::Int64(v) => v,
                _ => panic!("expected Int64"),
            };
            (id, *s)
        })
        .collect();
    assert_eq!(baseline.total_hits, 3);
    assert_eq!(baseline_scores.len(), 2);
    assert_eq!(baseline_scores[0].0, 1);

    // Concurrent commits AFTER `tx`'s snapshot: delete top doc (#1), update #2, insert #7.
    execute_sql(&engine, "DELETE FROM docs WHERE id = 1").unwrap();
    execute_sql(
        &engine,
        "UPDATE docs SET title = 'Desktop Tower', body = 'desktop only' WHERE id = 2",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO docs VALUES (7, 'laptop', 2000, 'Laptop', 'laptop')",
    )
    .unwrap();

    // `tx` must still see the exact pre-mutation total_hits, matched docs, and bit-exact BM25 scores!
    let snap_again = tx.fts_search("idx_docs_fts", "laptop", None, 2).unwrap();
    assert_eq!(snap_again.total_hits, 3);
    let snap_scores: Vec<(i64, f32)> = snap_again
        .rows
        .iter()
        .map(|(s, r)| {
            let id = match r.values()[0] {
                Value::Int64(v) => v,
                _ => panic!("expected Int64"),
            };
            (id, *s)
        })
        .collect();
    assert_eq!(
        snap_scores, baseline_scores,
        "snapshot BM25 scores and ranking must be unaffected by post-snapshot commits"
    );
    let snap_sql = match execute_sql_in_txn(
        &mut tx,
        "SELECT id FROM docs WHERE fts_match('laptop') ORDER BY bm25() DESC LIMIT 3",
    )
    .unwrap()
    {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query, got {other:?}"),
    };
    assert_eq!(snap_sql.len(), 3);
    assert_eq!(snap_sql[0][0], Value::Int64(1));

    // 3. Uncommitted own writes: insert a new doc, delete doc #1, update doc #3 -> verify own-write
    //    visibility AND top-K refill inside `tx`!
    let tbl = tx.table("docs").unwrap();
    let doc1_row_id = baseline.ids[0];
    tx.delete(tbl, doc1_row_id).unwrap();
    tx.insert(
        tbl,
        Row::new(vec![
            Value::Int64(99),
            Value::text("laptop"),
            Value::Int64(1500),
            Value::text("Quantum Laptop"),
            Value::text("quantum ultrabook"),
        ]),
    )
    .unwrap();
    let after_own = tx.fts_search("idx_docs_fts", "laptop", None, 2).unwrap();
    // Original 3 minus deleted #1 plus inserted #99 = 3 hits; top-K=2 refills with #99 and #2/#5!
    assert_eq!(after_own.total_hits, 3);
    assert_eq!(after_own.rows.len(), 2);
    let own_ids: Vec<i64> = after_own
        .rows
        .iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(v) => v,
            _ => panic!("expected Int64"),
        })
        .collect();
    assert!(!own_ids.contains(&1), "uncommitted delete must be excluded");
    assert!(own_ids.contains(&99), "uncommitted insert must be visible");
    let quantum = tx.fts_search("idx_docs_fts", "quantum", None, 5).unwrap();
    assert_eq!(quantum.total_hits, 1);
    assert_eq!(quantum.rows[0].1.values()[0], Value::Int64(99));
    drop(tx);

    // 4. SnapshotTooOld enforcement through Txn::guarded on fts_search & fts_rank_scored.
    let clock = rizzdb_txn::SimClock::new();
    let cfg = EngineConfig {
        clock: clock.clone(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let aged_engine = Engine::create(Arc::new(SimVfs::new(4202)), cfg).unwrap();
    execute_sql(
        &aged_engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&aged_engine, "CREATE FULLTEXT INDEX idx_t ON t (body)").unwrap();
    execute_sql(&aged_engine, "INSERT INTO t VALUES (1, 'hello world')").unwrap();
    let expired = aged_engine.begin();
    clock.advance(Duration::from_secs(16 * 60));
    aged_engine.gc();
    assert!(matches!(
        expired.fts_search("idx_t", "hello", None, 5),
        Err(Error::SnapshotTooOld { .. })
    ));
    assert!(matches!(
        expired.fts_rank_scored("idx_t", "hello", None, 5),
        Err(Error::SnapshotTooOld { .. })
    ));
}

#[test]
fn sql_fts_true_tf_bm25_and_exact_phrase_search() {
    let vfs = Arc::new(SimVfs::new(4209));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE catalog (
            id BIGINT PRIMARY KEY,
            title TEXT NOT NULL,
            body TEXT NOT NULL
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_catalog_fts ON catalog (title, body)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO catalog VALUES
            (1, 'NordTech Pro Ultrabook OLED HDR', 'fast ssd storage'),
            (2, 'NordTech Pro Ultrabook OLED OLED', 'fast ssd storage'),
            (3, 'NordTech Ultrabook Pro OLED HDR', 'reversed phrase in title'),
            (4, 'NordTech Pro', 'Ultrabook OLED display'),
            (5, 'Aether Gaming Laptop', 'includes Pro Ultrabook OLED OLED panel')",
    )
    .unwrap();

    // Check before checkpoint, after checkpoint, and after reopen from VFS (.fts v5 persisted).
    let check = |eng: &Engine, stage: &str| {
        // True TF BM25: equal-length docs 2 (tf=2) and 1 (tf=1) -> doc 2 ranks strictly above doc 1.
        let tf_rows = query_rows(
            eng,
            "SELECT id, bm25() AS score FROM catalog WHERE fts_match('oled') ORDER BY bm25() DESC LIMIT 5",
        );
        assert_eq!(
            tf_rows[0][0],
            Value::Int64(2),
            "{stage}: tf=2 title must rank #1"
        );
        let s0 = match tf_rows[0][1] {
            Value::Float64(v) => v,
            _ => panic!("expected Float64"),
        };
        let s1 = match tf_rows[1][1] {
            Value::Float64(v) => v,
            _ => panic!("expected Float64"),
        };
        assert!(
            s0 > s1,
            "{stage}: tf=2 score {s0:?} must exceed lower-tf score {s1:?}"
        );

        // Exact phrase `"pro ultrabook"` matches ONLY docs 1, 2 (title), and 5 (body);
        // rejects reversed order (3) and cross-field title->body boundary (4).
        let phrase_rows = query_rows(
            eng,
            "SELECT id FROM catalog WHERE fts_match('\"pro ultrabook\"') ORDER BY id ASC",
        );
        assert_eq!(
            phrase_rows,
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(2)],
                vec![Value::Int64(5)],
            ],
            "{stage}: exact phrase match"
        );

        // MATCH (...) AGAINST ('"oled oled"') matches ONLY docs 2 and 5.
        let dup_phrase = query_rows(
            eng,
            "SELECT id FROM catalog WHERE MATCH (title, body) AGAINST ('\"oled oled\"') ORDER BY id ASC",
        );
        assert_eq!(
            dup_phrase,
            vec![vec![Value::Int64(2)], vec![Value::Int64(5)]],
            "{stage}: repeated-word phrase match"
        );
    };

    check(&engine, "in-memory");
    engine.checkpoint().unwrap();
    check(&engine, "post-checkpoint");
    drop(engine);

    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    check(&reopened, "reopened-v5");
}
