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
    let tid = ro
        .table(&rizzdb_core::ObjectName::in_public("docs"))
        .unwrap();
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

    // 3. Uncommitted own writes: insert a new doc, delete untouched doc #5 -> verify own-write
    //    visibility AND top-K refill inside `tx`!
    let tbl = tx
        .table(&rizzdb_core::ObjectName::in_public("docs"))
        .unwrap();
    let doc5_row_id = tx.row_id_by_pk(tbl, &[Value::Int64(5)]).unwrap().unwrap();
    tx.delete(tbl, doc5_row_id).unwrap();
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
    // Original 3 minus deleted #5 plus inserted #99 = 3 hits; top-K=2 contains #1 and #99!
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
    assert!(!own_ids.contains(&5), "uncommitted delete must be excluded");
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

#[test]
fn sql_fts_top_k_bm25_pushdown_with_tie_breakers_parity() {
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query};

    let vfs = Arc::new(SimVfs::new(4211));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (
            id BIGINT PRIMARY KEY,
            name TEXT NOT NULL,
            price_cents BIGINT NOT NULL,
            tag TEXT
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_fts ON items USING FULLTEXT (name)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_price_id ON items (price_cents, id)",
    )
    .unwrap();

    // Insert 260 rows with out-of-order and negative primary keys so RowId order != id order,
    // plus a 154-row exact BM25 tie group (exercising WAND blocks, PK walk, ordered-index walk,
    // and minimal-column fetch).
    let mut tx = engine.begin();
    for i in 0..260i64 {
        let id = if i % 3 == 0 {
            -500 + i
        } else if i % 3 == 1 {
            5000 - i
        } else {
            100 + i
        };
        let name = if i < 6 {
            "pro pro ultrabook"
        } else if i < 160 {
            "pro ultrabook"
        } else if i < 230 {
            "pro laptop sleek"
        } else {
            "budget keyboard"
        };
        let price = ((i * 37) % 90) * 100 + 99;
        let tag_sql = if i % 5 == 0 {
            "NULL".to_owned()
        } else {
            format!("'t{}'", i % 7)
        };
        execute_sql_in_txn(
            &mut tx,
            &format!("INSERT INTO items VALUES ({id}, '{name}', {price}, {tag_sql})"),
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let assert_explain_top_k = |eng: &Engine, sql: &str, expected_ties: usize| {
        let plan = match execute_sql(eng, &format!("EXPLAIN {sql}")).unwrap() {
            SqlResult::Explain(p) => p,
            other => panic!("expected Explain, got {other:?}"),
        };
        assert!(
            plan.contains("FtsIndexScan") && plan.contains(&format!("ties={expected_ties}")),
            "expected FtsIndexScan top_k with ties={expected_ties}, got:\n{plan}"
        );
    };

    let assert_parity = |eng: &Engine, stage: &str, select_list: &str, order_limit: &str| {
        let fast_sql =
            format!("SELECT {select_list} FROM items WHERE fts_match('pro') {order_limit}");
        // Adding a trivial non-FTS predicate disables Top-K pushdown and forces full-scan sort.
        let ref_sql = format!(
            "SELECT {select_list} FROM items WHERE fts_match('pro') AND id >= -1000000 {order_limit}"
        );
        let fast = query_rows(eng, &fast_sql);
        let reference = query_rows(eng, &ref_sql);
        assert_eq!(fast, reference, "{stage}: parity mismatch for {fast_sql}");
    };

    let run_checks = |eng: &Engine, stage: &str| {
        assert_explain_top_k(
            eng,
            "SELECT id, name, bm25() AS score FROM items WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 20",
            1,
        );
        assert_explain_top_k(
            eng,
            "SELECT id, name, bm25() AS score FROM items WHERE fts_match('pro') ORDER BY bm25() DESC, price_cents ASC, id ASC LIMIT 20",
            2,
        );

        let cases = [
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 20",
            ),
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 20 OFFSET 10",
            ),
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id DESC LIMIT 20",
            ),
            (
                "id, name, bm25() AS score",
                "ORDER BY score DESC, 1 ASC LIMIT 15 OFFSET 4",
            ),
            (
                "id, price_cents, bm25() AS score",
                "ORDER BY bm25() DESC, price_cents ASC, id ASC LIMIT 25",
            ),
            (
                "id, price_cents, bm25() AS score",
                "ORDER BY bm25() DESC, price_cents ASC, id DESC LIMIT 25",
            ),
            (
                "id, tag, bm25() AS score",
                "ORDER BY bm25() DESC, tag ASC NULLS FIRST, id ASC LIMIT 20",
            ),
            (
                "id, tag, bm25() AS score",
                "ORDER BY bm25() DESC, tag DESC NULLS LAST, id ASC LIMIT 20",
            ),
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, LENGTH(name) DESC, id ASC LIMIT 20",
            ),
            // Large tie-only window (offset past all 6 high-TF docs into the 234-doc tied block).
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 30 OFFSET 15",
            ),
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id DESC LIMIT 30 OFFSET 15",
            ),
            // Small limit strictly inside the 6-doc high-TF tie group.
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 4",
            ),
            // Ask exceeding total matches.
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 1000",
            ),
            // Zero limit.
            (
                "id, name, bm25() AS score",
                "ORDER BY bm25() DESC, id ASC LIMIT 0",
            ),
        ];
        for (cols, tail) in cases {
            assert_parity(eng, stage, cols, tail);
        }
    };

    run_checks(&engine, "in-memory");

    // Uncommitted writes inside a live transaction (exercises MVCC overlay + non-walk fallback).
    let mut tx = engine.begin();
    execute_sql_in_txn(
        &mut tx,
        "INSERT INTO items VALUES (-9999, 'pro pro ultrabook', 50, 'aa')",
    )
    .unwrap();
    execute_sql_in_txn(&mut tx, "DELETE FROM items WHERE id = -500").unwrap();
    let fast_tx = execute_sql_query(
        &tx,
        "SELECT id, bm25() AS score FROM items WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 15",
    )
    .unwrap()
    .to_rows();
    let ref_tx = execute_sql_query(
        &tx,
        "SELECT id, bm25() AS score FROM items WHERE fts_match('pro') AND id >= -1000000 ORDER BY bm25() DESC, id ASC LIMIT 15",
    )
    .unwrap()
    .to_rows();
    assert_eq!(fast_tx, ref_tx, "uncommitted tx parity mismatch");
    assert_eq!(fast_tx[0][0], Value::Int64(-9999));
    tx.commit().unwrap();

    engine.checkpoint().unwrap();
    run_checks(&engine, "post-checkpoint");
    drop(engine);

    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    run_checks(&reopened, "reopened-v5");
}

#[test]
fn fts_order_by_ordinal_with_wildcard_and_ambiguous_alias() {
    use rizzdb_query::execute_sql_query;
    let engine = Engine::create(Arc::new(SimVfs::new(4299)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, rank BIGINT, body TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE FULLTEXT INDEX ft_body ON docs (body)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO docs VALUES \
            (1, 10, 'rust rust rust'), \
            (2, 30, 'rust alpha beta gamma'), \
            (3, 20, 'rust rust alpha beta')",
    )
    .unwrap();

    // `SELECT *, bm25() AS score` expands to 4 columns: (1:id, 2:rank, 3:body, 4:score).
    // `ORDER BY 2 DESC` must sort by `rank DESC` (id=2, 3, 1), NOT by `bm25() DESC` (id=1, 3, 2)!
    let by_rank = execute_sql_query(
        &engine.begin_read_only(),
        "SELECT *, bm25() AS score FROM docs WHERE fts_match('rust') ORDER BY 2 DESC LIMIT 3",
    )
    .unwrap()
    .to_rows();
    let ids_by_rank: Vec<Value> = by_rank.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids_by_rank,
        vec![Value::Int64(2), Value::Int64(3), Value::Int64(1)],
        "ORDER BY 2 DESC with SELECT *, bm25() must sort by rank, not bm25"
    );

    // `ORDER BY 4 DESC` targets `bm25() AS score` and must match `ORDER BY bm25() DESC` (id=1, 3, 2).
    let by_score = execute_sql_query(
        &engine.begin_read_only(),
        "SELECT *, bm25() AS score FROM docs WHERE fts_match('rust') ORDER BY 4 DESC LIMIT 3",
    )
    .unwrap()
    .to_rows();
    let by_bm25 = execute_sql_query(
        &engine.begin_read_only(),
        "SELECT *, bm25() AS score FROM docs WHERE fts_match('rust') ORDER BY bm25() DESC LIMIT 3",
    )
    .unwrap()
    .to_rows();
    assert_eq!(by_score, by_bm25);
    let ids_by_score: Vec<Value> = by_score.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids_by_score,
        vec![Value::Int64(1), Value::Int64(3), Value::Int64(2)],
        "ORDER BY 4 DESC with SELECT *, bm25() must sort by bm25"
    );

    // Duplicate alias `score` must NOT silently trigger BM25 top-K fast path; it must error as ambiguous.
    let amb = execute_sql_query(
        &engine.begin_read_only(),
        "SELECT rank AS score, bm25() AS score FROM docs WHERE fts_match('rust') ORDER BY score DESC LIMIT 3",
    );
    assert!(
        amb.is_err(),
        "ambiguous duplicate alias in FTS ORDER BY must fail instead of picking bm25(): {amb:?}"
    );
}

#[test]
fn fts_64bit_row_ids_end_to_end() {
    use rizzdb_query::execute_sql_query;
    use rizzdb_txn::Candidates;

    let vfs = Arc::new(SimVfs::new(4264));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE FULLTEXT INDEX idx_docs_fts ON docs (body)").unwrap();
    execute_sql(&engine, "CREATE INDEX idx_cat ON docs (cat)").unwrap();

    // Two rows with 32-bit sequences (0, 1).
    execute_sql(
        &engine,
        "INSERT INTO docs VALUES (1, 'a', 'quantum lattice'), (2, 'b', 'other topic')",
    )
    .unwrap();

    // Jump the table's sequence generator past u32::MAX.
    let high_base = u64::from(u32::MAX) + 100;
    let table_id = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("docs"))
        .unwrap();
    engine
        .test_advance_table_sequence(table_id, high_base)
        .unwrap();

    // Three rows with strictly 64-bit sequences (> u32::MAX), equal 4-token lengths so BM25
    // strictly orders id=3 (tf=3) > id=4 (tf=2) > id=5 (tf=1).
    execute_sql(
        &engine,
        "INSERT INTO docs VALUES
            (3, 'a', 'quantum quantum quantum lattice'),
            (4, 'b', 'quantum quantum alpha beta'),
            (5, 'a', 'quantum photonics alpha beta')",
    )
    .unwrap();

    let verify = |eng: &Engine, stage: &str| {
        let ro = eng.begin_read_only();

        // 1. Direct Txn::fts_search returns 64-bit `Candidates` in `hits.matched`.
        let all = ro.fts_search("idx_docs_fts", "quantum", None, 10).unwrap();
        assert_eq!(all.total_hits, 4, "{stage}: total_hits");
        assert_eq!(all.matched.len(), 4, "{stage}: matched len");
        let high_seqs: Vec<u64> = all
            .matched
            .iter()
            .filter(|&seq| seq > u64::from(u32::MAX))
            .collect();
        assert_eq!(
            high_seqs.len(),
            3,
            "{stage}: all 3 high-64-bit matches must survive in hits.matched"
        );
        assert_eq!(
            all.ids[0].sequence, high_seqs[0],
            "{stage}: highest-TF 64-bit row (id=3) ranks #1"
        );

        // 2. `within: Some(&Candidates)` containing ONLY > u32::MAX sequences filters accurately.
        let mut high_within = Candidates::new();
        high_within.insert(high_seqs[1]); // id=4
        high_within.insert(high_seqs[2]); // id=5

        let restricted = ro
            .fts_search("idx_docs_fts", "quantum", Some(&high_within), 10)
            .unwrap();
        assert_eq!(restricted.total_hits, 2, "{stage}: restricted total_hits");
        assert_eq!(
            restricted.matched, high_within,
            "{stage}: restricted matched"
        );

        let ranked = ro
            .fts_rank_scored("idx_docs_fts", "quantum", Some(&high_within), 10)
            .unwrap();
        let ranked_seqs: Vec<u64> = ranked.iter().map(|(id, _)| id.sequence).collect();
        assert_eq!(
            ranked_seqs,
            vec![high_seqs[1], high_seqs[2]],
            "{stage}: fts_rank_scored preserves 64-bit within filter and BM25 order"
        );

        // 3. SQL general WHERE fts_match pushdown.
        let general = execute_sql_query(
            &ro,
            "SELECT id FROM docs WHERE fts_match('quantum') ORDER BY id ASC",
        )
        .unwrap()
        .to_rows();
        assert_eq!(
            general,
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(3)],
                vec![Value::Int64(4)],
                vec![Value::Int64(5)],
            ],
            "{stage}: SQL WHERE fts_match"
        );

        // 4. SQL Top-K BM25 pushdown + extra FTS match predicate (exercises `page_bm` as `within`).
        let topk = execute_sql_query(
            &ro,
            "SELECT id, fts_match('photonics') FROM docs WHERE fts_match('quantum') ORDER BY bm25() DESC LIMIT 4",
        )
        .unwrap()
        .to_rows();
        assert_eq!(topk.len(), 4, "{stage}: SQL top-K len");
        assert_eq!(topk[0][0], Value::Int64(3), "{stage}: SQL top-K #1");
        for row in &topk {
            let expected_photonics = row[0] == Value::Int64(5);
            assert_eq!(
                row[1],
                Value::Bool(expected_photonics),
                "{stage}: extra fts_match on top-K page for row {:?}",
                row[0]
            );
        }

        // 5. SQL SELECT-only FTS override (`match_sets` lookup on 64-bit RowId).
        let proj = execute_sql_query(
            &ro,
            "SELECT id, fts_match('quantum'), bm25('quantum') > 0 FROM docs ORDER BY id ASC",
        )
        .unwrap()
        .to_rows();
        assert_eq!(
            proj,
            vec![
                vec![Value::Int64(1), Value::Bool(true), Value::Bool(true)],
                vec![Value::Int64(2), Value::Bool(false), Value::Bool(false)],
                vec![Value::Int64(3), Value::Bool(true), Value::Bool(true)],
                vec![Value::Int64(4), Value::Bool(true), Value::Bool(true)],
                vec![Value::Int64(5), Value::Bool(true), Value::Bool(true)],
            ],
            "{stage}: SQL SELECT fts_match / bm25"
        );

        // 6. SQL aggregate FTS pushdown.
        let agg = execute_sql_query(
            &ro,
            "SELECT cat, COUNT(*) FROM docs WHERE fts_match('quantum') GROUP BY cat ORDER BY cat ASC",
        )
        .unwrap()
        .to_rows();
        assert_eq!(
            agg,
            vec![
                vec![Value::text("a"), Value::Int64(3)],
                vec![Value::text("b"), Value::Int64(1)],
            ],
            "{stage}: SQL aggregate FTS pushdown"
        );

        // 7. SQL FTS BM25 top-k over 64-bit row IDs.
        let top_all = execute_sql_query(
            &ro,
            "SELECT id FROM docs WHERE fts_match('quantum') ORDER BY bm25() DESC LIMIT 10",
        )
        .unwrap()
        .to_rows();
        assert_eq!(top_all.len(), 4, "{stage}: SQL FTS BM25 total");
        assert_eq!(top_all[0][0], Value::Int64(3), "{stage}: SQL FTS BM25 #1");

        // 8. SQL FTS with bitmap filter and residual filter over 64-bit row IDs.
        let top_high = execute_sql_query(
            &ro,
            "SELECT id FROM docs WHERE fts_match('quantum') AND cat = 'a' AND id >= 3 \
             ORDER BY bm25() DESC LIMIT 10",
        )
        .unwrap()
        .to_rows();
        assert_eq!(
            top_high,
            vec![vec![Value::Int64(3)], vec![Value::Int64(5)]],
            "{stage}: filtered SQL FTS BM25 order over 64-bit rows"
        );
    };

    verify(&engine, "live");

    // Persist via checkpoint and reopen to verify `has_u64_row_ids` survives restart.
    engine.checkpoint().unwrap();
    drop(engine);
    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    verify(&reopened, "reopened");
}

#[test]
fn shredded_json_fts_phrase_preserves_canonical_key_order() {
    let vfs = Arc::new(SimVfs::new(4271));
    let engine = Engine::create(
        vfs.clone(),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Column,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, doc JSON NOT NULL)",
    )
    .unwrap();
    // Mixed-type `"b"` (text on row 1, int on row 2) stays in residual while `"a"` and `"c"`
    // shred into text subcolumns; nested keys `"a.z"` vs `"a-b"` test path-segment ordering.
    execute_sql(
        &engine,
        r#"INSERT INTO docs VALUES
            (1, '{"a": "alpha", "b": "beta", "c": "gamma"}'),
            (2, '{"a": "x", "b": 42, "c": "y"}'),
            (3, '{"a": {"z": "one"}, "a-b": "two"}')"#,
    )
    .unwrap();
    // Checkpoint into a clean column run BEFORE creating the FULLTEXT index so bulk build
    // hits the clean column-run shredded path.
    engine.checkpoint().unwrap();
    execute_sql(&engine, "CREATE FULLTEXT INDEX idx_doc_fts ON docs (doc)").unwrap();

    let check = |eng: &Engine, stage: &str| {
        let ab = query_rows(
            eng,
            "SELECT id FROM docs WHERE fts_match('\"alpha beta\"') ORDER BY id",
        );
        assert_eq!(
            ab,
            vec![vec![Value::Int64(1)]],
            "{stage}: alpha beta must match row 1"
        );
        let ag = query_rows(
            eng,
            "SELECT id FROM docs WHERE fts_match('\"alpha gamma\"') ORDER BY id",
        );
        assert!(
            ag.is_empty(),
            "{stage}: alpha gamma must NOT match row 1 across residual key b"
        );
        let nested = query_rows(
            eng,
            "SELECT id FROM docs WHERE fts_match('\"one two\"') ORDER BY id",
        );
        assert_eq!(
            nested,
            vec![vec![Value::Int64(3)]],
            "{stage}: canonical nested key order a.z before a-b"
        );
    };

    check(&engine, "built_from_clean_column_run");
    engine.checkpoint().unwrap();
    drop(engine);
    let reopened = Engine::open(
        vfs,
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Column,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    check(&reopened, "reopened");
}

#[test]
fn ms0029_red_team_p0_and_p1_regressions() {
    use rizzdb_core::Json;
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query, prepare_sql};

    let engine = Engine::create(Arc::new(SimVfs::new(4272)), EngineConfig::default()).unwrap();

    // 1. Domain 3 P0-1: NATURAL JOIN SlotId shift in decorrelation (outer AND inner).
    execute_sql(
        &engine,
        "CREATE TABLE na (id BIGINT PRIMARY KEY, aval BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nb (id BIGINT PRIMARY KEY, bval BIGINT, bsecret BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nc (id BIGINT PRIMARY KEY, cid BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nd (id BIGINT PRIMARY KEY, dval BIGINT, dother BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO na VALUES (1, 10)").unwrap();
    execute_sql(&engine, "INSERT INTO nb VALUES (1, 200, 999)").unwrap();
    execute_sql(&engine, "INSERT INTO nc VALUES (1, 999)").unwrap();
    execute_sql(&engine, "INSERT INTO nd VALUES (1, 10, 777)").unwrap();

    let outer_nat = query_rows(
        &engine,
        "SELECT na.id, nb.bval FROM na NATURAL JOIN nb \
         WHERE EXISTS (SELECT 1 FROM nc WHERE nc.cid = nb.bval)",
    );
    assert!(
        outer_nat.is_empty(),
        "outer NATURAL JOIN + EXISTS must not shift SlotId onto bsecret: {outer_nat:?}"
    );
    let inner_nat = query_rows(
        &engine,
        "SELECT na.id FROM na \
         WHERE EXISTS (SELECT 1 FROM nb NATURAL JOIN nd WHERE nd.dval = na.aval)",
    );
    assert_eq!(
        inner_nat,
        vec![vec![Value::Int64(1)]],
        "inner NATURAL JOIN + EXISTS must not drop matching row"
    );

    // 2. Domain 3 P0-2: STRING_AGG & ORDER BY agg inside EXISTS / outer SELECT.
    execute_sql(
        &engine,
        "CREATE TABLE orders (id BIGINT PRIMARY KEY, name TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, order_id BIGINT, name TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO orders VALUES (1, 'a'), (2, 'b')").unwrap();
    execute_sql(&engine, "INSERT INTO items VALUES (100, 1, 'apple')").unwrap();

    let exists_sagg = query_rows(
        &engine,
        "SELECT o.id FROM orders o \
         WHERE EXISTS (SELECT STRING_AGG(i.name, ',') FROM items i WHERE i.order_id = o.id) \
         ORDER BY o.id",
    );
    assert_eq!(
        exists_sagg,
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]],
        "ungrouped STRING_AGG subquery always produces 1 row => EXISTS is TRUE for all outer rows"
    );
    let outer_sagg = query_rows(
        &engine,
        "SELECT STRING_AGG(o.name, ',') FROM orders o \
         WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id)",
    );
    assert_eq!(outer_sagg, vec![vec![Value::text("a")]]);

    // 3. Domain 3 P0-3: Sibling CTE / inner derived table column hijacking in correlated subquery.
    let sib_cte = query_rows(
        &engine,
        "SELECT o.id, ( \
            WITH c1 AS (SELECT i.id FROM items i WHERE i.order_id = o.id), \
                 c2 AS (SELECT id FROM c1) \
            SELECT id FROM c2 \
         ) AS item_id \
         FROM orders o ORDER BY o.id",
    );
    assert_eq!(
        sib_cte,
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Null],
        ],
        "sibling CTE c2 must read c1.id (100), not outer o.id (1)"
    );
    let derived_cte = query_rows(
        &engine,
        "SELECT o.id, ( \
            WITH c1 AS (SELECT i.id FROM items i WHERE i.order_id = o.id) \
            SELECT id FROM (SELECT id FROM c1) d \
         ) AS item_id \
         FROM orders o ORDER BY o.id",
    );
    assert_eq!(
        derived_cte,
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Null],
        ]
    );

    // 4. Domain 4 P0-1: Dropped column collision in qualify_group_by_for_join.
    execute_sql(
        &engine,
        "CREATE TABLE ga (id BIGINT PRIMARY KEY, cat BIGINT, v BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE gb (id BIGINT PRIMARY KEY, cat BIGINT, w BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE gb DROP COLUMN cat").unwrap();
    execute_sql(&engine, "INSERT INTO ga VALUES (1, 10, 5), (2, 10, 7)").unwrap();
    execute_sql(&engine, "INSERT INTO gb VALUES (1, 100), (2, 200)").unwrap();
    assert!(
        execute_sql(
            &engine,
            "SELECT gb.cat, SUM(ga.v) + 1 AS total FROM ga JOIN gb ON ga.id = gb.id GROUP BY cat"
        )
        .is_err(),
        "dropped column gb.cat must fail instead of silently resolving to ga.cat"
    );
    let valid_gb = query_rows(
        &engine,
        "SELECT ga.cat, ga.id, SUM(ga.v) + 1 AS total \
         FROM ga JOIN gb ON ga.id = gb.id GROUP BY cat, ga.id ORDER BY ga.id",
    );
    assert_eq!(
        valid_gb,
        vec![
            vec![Value::Int64(10), Value::Int64(1), Value::Int64(6)],
            vec![Value::Int64(10), Value::Int64(2), Value::Int64(8)],
        ]
    );

    // 5. Domain 4 P0-2 + P1-6c: Json range comparison via PreparedSql & MIN/MAX on Json rejected.
    execute_sql(
        &engine,
        "CREATE TABLE jdocs (id BIGINT PRIMARY KEY, meta JSON NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_jdocs_meta ON jdocs USING BITMAP (meta)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_jdocs_fts ON jdocs (body)",
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO jdocs VALUES (1, '{"brand":"acme"}', 'rust engine')"#,
    )
    .unwrap();

    let prep = prepare_sql(
        "SELECT id, JSON_TEXT(meta, '$.brand') FROM jdocs \
         WHERE meta > $1 AND JSON_TEXT(meta, '$.brand') = 'acme'",
    )
    .unwrap();
    assert!(
        prep.execute(&engine, &[Value::Json(Json::parse(r#"{"a":1}"#).unwrap())])
            .is_err(),
        "Json range comparison via PreparedSql must fail"
    );
    assert!(
        execute_sql(&engine, "SELECT MIN(meta) FROM jdocs WHERE id + 0 > 0").is_err(),
        "MIN on Json must fail"
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT DISTINCT id, bm25() AS s FROM jdocs WHERE fts_match('rust') ORDER BY body"
        )
        .is_err(),
        "SELECT DISTINCT with non-projected ORDER BY column in FTS pushdown must fail (42P10)"
    );
    assert!(
        matches!(
            execute_sql(&engine, "SELECT ABS(-9223372036854775808)"),
            Err(rizzdb_core::Error::NumericOverflow)
        ),
        "ABS(i64::MIN) must return NumericOverflow"
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT o.id, o.meta FROM jdocs o \
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id) \
             ORDER BY o.meta"
        )
        .is_err(),
        "ORDER BY Json in decorrelated EXISTS must fail"
    );

    // 6. Domain 2 P1-1: Transactional TRUNCATE uses O(1) Txn::truncate_table and rolls back cleanly.
    let mut tx = engine.begin();
    execute_sql_in_txn(&mut tx, "TRUNCATE TABLE na").unwrap();
    assert_eq!(
        execute_sql_query(&tx, "SELECT COUNT(*) FROM na")
            .unwrap()
            .to_rows(),
        vec![vec![Value::Int64(0)]]
    );
    drop(tx); // rollback
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM na"),
        vec![vec![Value::Int64(1)]]
    );
    let mut tx = engine.begin();
    execute_sql_in_txn(&mut tx, "TRUNCATE TABLE na").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM na"),
        vec![vec![Value::Int64(0)]]
    );
}

#[test]
fn verification_audit_sql_ir_bitmap_and_cancel_regressions() {
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(4273)), EngineConfig::default()).unwrap();

    // 1. Bind failures in SELECT expressions must not silently rewrite to NULL, and HAVING
    //    aliases must survive coercion rewriting.
    execute_sql(&engine, "CREATE TABLE ca (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE cb (id BIGINT PRIMARY KEY, y BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO ca VALUES (1, 10)").unwrap();
    execute_sql(&engine, "INSERT INTO cb VALUES (1, 20)").unwrap();
    let having_res = query_rows(
        &engine,
        "SELECT ca.id AS id, COALESCE(ca.x, 0) FROM ca JOIN cb ON ca.id = cb.id \
         GROUP BY ca.id, ca.x HAVING id > 0",
    );
    assert_eq!(
        having_res,
        vec![vec![Value::Int64(1), Value::Int64(10)]],
        "HAVING alias over joined table must preserve matching group"
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT COALESCE(id, 0) FROM ca JOIN cb ON ca.id = cb.id"
        )
        .is_err(),
        "ambiguous column inside COALESCE must return a bind error rather than NULL"
    );

    // 2. Excessively nested array cast dimensions must return InvalidQuery cleanly.
    assert!(
        matches!(
            execute_sql(&engine, "SELECT '{}'::INT[][][][][][][]"),
            Err(rizzdb_core::Error::InvalidQuery { .. })
        ),
        "7-dimensional array cast must fail cleanly with InvalidQuery"
    );

    // 3. CTE shadowing a base table with different column types inside EXISTS.
    execute_sql(
        &engine,
        "CREATE TABLE shadow_t (id BIGINT PRIMARY KEY, a DOUBLE, b BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO shadow_t VALUES (1, 1.5, 2)").unwrap();
    let shadow_div = query_rows(
        &engine,
        "WITH shadow_t AS (SELECT 1 AS a, 2 AS b) \
         SELECT a / b FROM shadow_t WHERE EXISTS (SELECT 1 FROM ca WHERE ca.id = shadow_t.a)",
    );
    assert_eq!(
        shadow_div,
        vec![vec![Value::Int32(0)]],
        "CTE shadowing base table must use CTE INT/INT division rather than base DOUBLE/INT"
    );
    let shadow_dec = query_rows(
        &engine,
        "WITH shadow_t AS (SELECT CAST(1.5 AS DECIMAL(10, 2)) AS a, CAST(1.5 AS DOUBLE) AS b) \
         SELECT 1 FROM shadow_t WHERE a = b AND EXISTS (SELECT 1 FROM ca WHERE ca.id = 1)",
    );
    assert_eq!(
        shadow_dec,
        vec![vec![Value::Int32(1)]],
        "CTE (Decimal, Float64) equality must coerce cleanly inside decorrelated EXISTS"
    );

    // 4. Untyped NULL in UNION arms must infer the peer branch type rather than Int64.
    let union_null = query_rows(&engine, "SELECT NULL UNION ALL SELECT 'ok'");
    assert_eq!(union_null, vec![vec![Value::Null], vec![Value::text("ok")]]);
    let union_derived = query_rows(
        &engine,
        "SELECT v FROM (SELECT NULL AS v UNION ALL SELECT 'ok' AS v) u \
         WHERE EXISTS (SELECT 1 FROM ca WHERE ca.id = 1) ORDER BY v",
    );
    assert_eq!(
        union_derived,
        vec![vec![Value::text("ok")], vec![Value::Null]]
    );

    // 5. Nested EXISTS referencing a CTE column that shadows an outer table column.
    execute_sql(
        &engine,
        "CREATE TABLE out_t (id BIGINT PRIMARY KEY, x BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO out_t VALUES (1, 999)").unwrap();
    let nested_cte = query_rows(
        &engine,
        "SELECT o.id FROM out_t o WHERE EXISTS ( \
             WITH c AS (SELECT 10 AS x) \
             SELECT 1 FROM c WHERE EXISTS (SELECT 1 FROM ca WHERE ca.x = c.x) \
         )",
    );
    assert_eq!(
        nested_cte,
        vec![vec![Value::Int64(1)]],
        "nested EXISTS must resolve c.x against inner CTE c rather than outer o.x"
    );

    // 6. Correlated table-valued function arguments inside EXISTS.
    execute_sql(
        &engine,
        "CREATE TABLE tvf_o (id BIGINT PRIMARY KEY, n BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO tvf_o VALUES (1, 0), (2, 3)").unwrap();
    let tvf_res = query_rows(
        &engine,
        "SELECT o.id FROM tvf_o o \
         WHERE EXISTS (SELECT 1 FROM generate_series(1, o.n) AS g(v) WHERE g.v = o.id)",
    );
    assert_eq!(
        tvf_res,
        vec![vec![Value::Int64(2)]],
        "correlated generate_series argument must bind against outer table"
    );

    // 7. JsonBitmap nested '$' key path (`$.$.brand`) must not strip the literal `$` key.
    execute_sql(
        &engine,
        "CREATE TABLE jb_dollar (id BIGINT PRIMARY KEY, meta JSON NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_jb_dollar ON jb_dollar USING BITMAP (meta)",
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO jb_dollar VALUES (1, '{"brand":"acme"}'), (2, '{"$":{"brand":"acme"}}')"#,
    )
    .unwrap();
    let jb_rows = query_rows(
        &engine,
        "SELECT id, JSON_TEXT(meta, '$.$.brand') FROM jb_dollar \
         WHERE JSON_TEXT(meta, '$.$.brand') = 'acme'",
    );
    assert_eq!(
        jb_rows,
        vec![vec![Value::Int64(2), Value::text("acme")]],
        "JsonBitmap lookup for $.$.brand must preserve the literal '$' key segment"
    );

    // 8. Over-budget JsonBitmap candidate fetch falls back cleanly without latching Meter::exceeded.
    execute_sql(
        &engine,
        "CREATE TABLE jb_big (id BIGINT PRIMARY KEY, meta JSON NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_jb_big ON jb_big USING BITMAP (meta)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        for i in 1..=200 {
            execute_sql_in_txn(
                &mut tx,
                &format!(r#"INSERT INTO jb_big VALUES ({i}, '{{"tag":"hot"}}')"#),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let pool = rizzdb_query::QueryMemoryPool::new(1024);
    let fallback_rows = {
        let st = pool.statement();
        let tx = engine.begin();
        st.run(&tx, || {
            execute_sql_query(
                &tx,
                "SELECT COUNT(*) FROM jb_big WHERE JSON_TEXT(meta, '$.tag') = 'hot'",
            )
        })
    }
    .unwrap()
    .to_rows();
    assert_eq!(
        fallback_rows,
        vec![vec![Value::Int64(200)]],
        "tight pool JsonBitmap query must succeed cleanly via bounded path or fallback"
    );
    assert_eq!(pool.used(), 0, "pool bytes must be fully refunded");

    // 9. Cancelled FTS search returns Error::QueryCancelled cooperatively.
    execute_sql(
        &engine,
        "CREATE TABLE fts_cancel (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_fts_cancel ON fts_cancel (body)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO fts_cancel VALUES (1, 'rust storage engine'), (2, 'rust query engine')",
    )
    .unwrap();
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cancel_err = {
        let st = std::sync::Arc::new(rizzdb_query::Statement::new().with_cancel_flag(flag));
        let tx = engine.begin();
        st.run(&tx, || {
            execute_sql_query(
                &tx,
                "SELECT id FROM fts_cancel WHERE fts_match('rust engine')",
            )
        })
    };
    assert!(
        matches!(cancel_err, Err(rizzdb_core::Error::QueryCancelled { .. })),
        "cancelled FTS query must return QueryCancelled, got {cancel_err:?}"
    );
}

#[test]
fn final_blind_audit_p0_regressions() {
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(4274)), EngineConfig::default()).unwrap();

    // 1. LEFT SEMI JOIN must not shift subsequent table SlotIds in decorrelated EXISTS.
    execute_sql(&engine, "CREATE TABLE sa (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sb (id BIGINT PRIMARY KEY, pad BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sc (id BIGINT PRIMARY KEY, x BIGINT, y BIGINT, z BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE TABLE sd (k BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO sa VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO sb VALUES (1, 999)").unwrap();
    execute_sql(&engine, "INSERT INTO sc VALUES (1, 10, 20, 30)").unwrap();
    execute_sql(&engine, "INSERT INTO sd VALUES (1)").unwrap();

    assert_eq!(
        query_rows(
            &engine,
            "SELECT sa.id, sc.x FROM sa \
             LEFT SEMI JOIN sb ON sa.id = sb.id \
             JOIN sc ON sa.id = sc.id \
             WHERE EXISTS (SELECT 1 FROM sd WHERE sd.k = sa.id)",
        ),
        vec![vec![Value::Int64(1), Value::Int64(10)]],
        "outer LEFT SEMI JOIN must not shift sc.x SlotId onto sc.z"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sa.id FROM sa \
             WHERE EXISTS ( \
                 SELECT 1 FROM sd \
                 LEFT SEMI JOIN sb ON sd.k = sb.id \
                 JOIN sc ON sd.k = sc.id \
                 WHERE sc.x = sa.id * 10 \
             )",
        ),
        vec![vec![Value::Int64(1)]],
        "inner LEFT SEMI JOIN must not shift sc.x SlotId"
    );

    // 2. Later CTE shadowing a base table must not retroactively overwrite earlier CTE's columns.
    execute_sql(
        &engine,
        "CREATE TABLE ct_t (id BIGINT PRIMARY KEY, secret BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ct_o (id BIGINT PRIMARY KEY, secret BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO ct_t VALUES (1, 10)").unwrap();
    execute_sql(&engine, "INSERT INTO ct_o VALUES (1, 999)").unwrap();
    assert!(
        query_rows(
            &engine,
            "SELECT ct_o.id FROM ct_o WHERE EXISTS ( \
                 WITH c AS (SELECT * FROM ct_t), \
                      ct_t AS (SELECT 1 AS z) \
                 SELECT 1 FROM c WHERE secret = 999 \
             )",
        )
        .is_empty(),
        "earlier CTE `c` must keep `secret` from base table ct_t rather than outer ct_o"
    );

    // 3. UNION with nested VALUES (NULL), (0.1) must propagate Decimal(38, 1) to outer UNION.
    execute_sql(&engine, "CREATE TABLE ud (id BIGINT PRIMARY KEY, k DOUBLE)").unwrap();
    execute_sql(&engine, "INSERT INTO ud VALUES (1, 0.1)").unwrap();
    let union_val = query_rows(
        &engine,
        "SELECT s.x FROM (SELECT 1 AS x UNION VALUES (NULL), (0.1)) s \
         WHERE EXISTS (SELECT 1 FROM ud WHERE ud.k = s.x)",
    );
    assert_eq!(
        union_val.len(),
        1,
        "nested VALUES (NULL), (0.1) inside UNION must match FLOAT 0.1 in EXISTS"
    );

    // 4. UNION with `*` before untyped NULL must align column indices after wildcard expansion.
    execute_sql(&engine, "CREATE TABLE ut1 (a BIGINT PRIMARY KEY, b BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO ut1 VALUES (1, NULL)").unwrap();
    assert!(
        execute_sql(
            &engine,
            "SELECT 1, 'hello', 99 UNION SELECT *, NULL FROM ut1"
        )
        .is_err(),
        "Text UNION Int64 after wildcard expansion must fail"
    );
    execute_sql(&engine, "CREATE TABLE ut2 (a BIGINT PRIMARY KEY, b DOUBLE)").unwrap();
    execute_sql(&engine, "INSERT INTO ut2 VALUES (1, 1.5)").unwrap();
    let ut2_rows = query_rows(
        &engine,
        "SELECT 1, 1, 99 UNION SELECT *, NULL FROM ut2 ORDER BY 2",
    );
    assert_eq!(ut2_rows.len(), 2);
    execute_sql(&engine, "CREATE TABLE ut3 (a BIGINT PRIMARY KEY, b TEXT)").unwrap();
    execute_sql(&engine, "INSERT INTO ut3 VALUES (1, 'hello')").unwrap();
    let ut3_rows = query_rows(
        &engine,
        "SELECT *, NULL FROM ut3 UNION SELECT 2, 'foo', 'world' ORDER BY 1",
    );
    assert_eq!(
        ut3_rows,
        vec![
            vec![Value::Int64(1), Value::text("hello"), Value::Null],
            vec![Value::Int64(2), Value::text("foo"), Value::text("world")],
        ]
    );

    // 5. Correlated NATURAL [LEFT] JOIN preserves right-hand common columns for `b.*` and `b.id`.
    execute_sql(
        &engine,
        "CREATE TABLE nja (id BIGINT PRIMARY KEY, x BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE njb (id BIGINT PRIMARY KEY, y BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE TABLE njc (k BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO nja VALUES (1, 10), (2, 20)").unwrap();
    execute_sql(&engine, "INSERT INTO njb VALUES (1, 100)").unwrap();
    execute_sql(&engine, "INSERT INTO njc VALUES (1)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT njb.* FROM nja NATURAL JOIN njb \
             WHERE EXISTS (SELECT 1 FROM njc WHERE njc.k = nja.id)",
        ),
        vec![vec![Value::Int64(1), Value::Int64(100)]],
        "SELECT njb.* over correlated NATURAL JOIN must include njb.id"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT nja.id, njb.y FROM nja NATURAL LEFT JOIN njb \
             WHERE EXISTS (SELECT 1 FROM njc WHERE njc.k = njb.id)",
        ),
        vec![vec![Value::Int64(1), Value::Int64(100)]],
        "correlated predicate on right-hand NATURAL LEFT JOIN key njb.id must succeed"
    );

    // 6. PK-lookup joins (with and without LIMIT) must enforce QueryMemoryPool even when
    //    post-fetch filters discard all fetched rows.
    execute_sql(
        &engine,
        "CREATE TABLE pj_orders (id BIGINT PRIMARY KEY, prod_id BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE pj_products (id BIGINT PRIMARY KEY, flag BIGINT, payload TEXT)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        let big = "x".repeat(4_096);
        for i in 1..=200 {
            execute_sql_in_txn(&mut tx, &format!("INSERT INTO pj_orders VALUES ({i}, {i})"))
                .unwrap();
            execute_sql_in_txn(
                &mut tx,
                &format!("INSERT INTO pj_products VALUES ({i}, 0, '{big}')"),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let tight_pool = rizzdb_query::QueryMemoryPool::new(64 * 1024);
    // Unordered PK-lookup joins (with and without LIMIT) exceed 64 KiB during speculative
    // DriveLeft PK batching, fall back cleanly via SpeculativeGuard to GraceJoinStep, and stay
    // strictly within the 64 KiB pool.
    for sql in [
        "SELECT o.id, p.payload FROM pj_orders o \
         INNER JOIN pj_products p ON o.prod_id = p.id \
         WHERE p.flag = 1 LIMIT 1000",
        "SELECT o.id, p.payload FROM pj_orders o \
         INNER JOIN pj_products p ON o.prod_id = p.id \
         WHERE p.flag = 1",
    ] {
        let st = tight_pool.statement();
        let res = {
            let tx = engine.begin();
            st.run(&tx, || execute_sql_query(&tx, sql))
        }
        .unwrap_or_else(|e| {
            panic!("64 KiB spillable PK-lookup join should fall back to Grace hash join: {e:?}")
        });
        assert_eq!(res.row_count(), 0);
        assert!(st.peak_charged() <= 64 * 1024);
        assert_eq!(tight_pool.used(), 0);
    }
    // Ordered LIMIT PK-lookup join (`fill_window`) also runs inside `SpeculativeGuard` and falls
    // back cleanly to `GraceJoinStep` when the lookup batch exceeds the 64 KiB pool, both when
    // post-fetch filters discard all rows and when rows match.
    for (sql, want_rows) in [
        (
            "SELECT o.id, p.payload FROM pj_orders o \
             INNER JOIN pj_products p ON o.prod_id = p.id \
             WHERE p.flag = 1 ORDER BY o.id LIMIT 1000",
            0usize,
        ),
        (
            "SELECT o.id, p.payload FROM pj_orders o \
             INNER JOIN pj_products p ON o.prod_id = p.id \
             WHERE p.flag = 0 ORDER BY o.id LIMIT 10",
            10usize,
        ),
    ] {
        let st = tight_pool.statement();
        let res = {
            let tx = engine.begin();
            st.run(&tx, || execute_sql_query(&tx, sql))
        }
        .unwrap_or_else(|e| {
            panic!("64 KiB ordered LIMIT PK-lookup join should fall back to GraceJoinStep: {e:?}")
        });
        assert_eq!(res.row_count(), want_rows, "row count mismatch for `{sql}`");
        if want_rows > 0 {
            let got_ids: Vec<Value> = res.to_rows().into_iter().map(|r| r[0].clone()).collect();
            let want_ids: Vec<Value> = (1..=10_i64).map(Value::Int64).collect();
            assert_eq!(got_ids, want_ids, "ordered LIMIT ids mismatch");
        }
        assert!(st.peak_charged() <= 64 * 1024);
        assert_eq!(tight_pool.used(), 0);
    }

    // 7. Repeated FTS query tokens deduplicate and stay fast & bounded.
    execute_sql(
        &engine,
        "CREATE TABLE fts_rep (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_fts_rep ON fts_rep (body)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO fts_rep VALUES (1, 'rust database')").unwrap();
    let repeated = "rust ".repeat(5_000);
    let rep_rows = query_rows(
        &engine,
        &format!("SELECT id FROM fts_rep WHERE fts_match('{repeated}')"),
    );
    assert_eq!(rep_rows, vec![vec![Value::Int64(1)]]);
}

#[test]
fn verification_round2_p0_regressions() {
    use rizzdb_core::Value;
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(4275)), EngineConfig::default()).unwrap();

    // 1. Cross-precision Decimal range filter with ordered index must not fail with TypeMismatch.
    execute_sql(
        &engine,
        "CREATE TABLE fdec (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, price DECIMAL(5, 2) NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_fdec_cat ON fdec USING BITMAP (cat)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX idx_fdec_price ON fdec (price)").unwrap();
    execute_sql(&engine, "INSERT INTO fdec VALUES (1, 'a', 50.00)").unwrap();
    {
        let ro = engine.begin_read_only();
        let rows = execute_sql_query(
            &ro,
            "SELECT cat, COUNT(*) FROM fdec WHERE price >= 10.00 AND price < 1000.00 GROUP BY cat",
        )
        .unwrap()
        .to_rows();
        assert_eq!(rows, vec![vec![Value::text("a"), Value::Int64(1)]]);
    }

    // 2. LEFT SEMI JOIN ON clause inside subqueries must resolve right-hand columns locally.
    execute_sql(&engine, "CREATE TABLE so (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s_a (id BIGINT PRIMARY KEY, k BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s_b (id BIGINT PRIMARY KEY, v BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO so VALUES (1, 999)").unwrap();
    execute_sql(&engine, "INSERT INTO s_a VALUES (1, 1)").unwrap();
    execute_sql(&engine, "INSERT INTO s_b VALUES (1, 1)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT so.id FROM so \
             WHERE EXISTS (SELECT 1 FROM s_a LEFT SEMI JOIN s_b AS so ON s_a.id = so.id AND so.v = 1)",
        ),
        vec![vec![Value::Int64(1)]],
        "Semi join right-hand table aliased to outer qualifier must bind locally in ON"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT so.id FROM so \
             WHERE EXISTS ( \
                 SELECT 1 FROM s_a LEFT SEMI JOIN s_b ON s_a.id = s_b.id AND v = 1 \
                 WHERE s_a.k <= so.id \
             )",
        ),
        vec![vec![Value::Int64(1)]],
        "Semi join unqualified right-hand column in ON must not be hijacked to outer so.v"
    );

    // 3. Derived-table default column names (`?column?`) must shadow outer columns accurately.
    execute_sql(
        &engine,
        "CREATE TABLE do_t (id BIGINT PRIMARY KEY, \"?column?\" INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE da_t (id BIGINT PRIMARY KEY, x BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO do_t VALUES (1, 999)").unwrap();
    execute_sql(&engine, "INSERT INTO da_t VALUES (1, 5)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT do_t.id, (SELECT \"?column?\" FROM (SELECT x + 1 FROM da_t) s) FROM do_t",
        ),
        vec![vec![Value::Int64(1), Value::Int64(6)]],
        "derived table default name `?column?` must shadow outer `do_t.\"?column?\"`"
    );

    // 4. Chained multi-dimensional array casts over nested PG_ARRAY must honor MAX_AST_NODES.
    let inner = vec!["1"; 2_000].join(",");
    let casts = "::int[][]".repeat(80);
    let sql = format!("SELECT ARRAY[ARRAY[{inner}]]{casts}");
    assert!(
        matches!(
            rizzdb_sql::parse(&sql),
            Err(rizzdb_core::Error::InvalidQuery { .. })
        ),
        "chained multi-dimensional array cast exceeding MAX_AST_NODES must fail cleanly"
    );

    // 5. UNION arm with scalar subquery `(SELECT * FROM t LIMIT 1)` must not be treated as untyped NULL.
    execute_sql(&engine, "CREATE TABLE ut_txt (x TEXT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO ut_txt VALUES ('hello')").unwrap();
    assert!(
        execute_sql(
            &engine,
            "SELECT 1 UNION ALL SELECT (SELECT * FROM ut_txt LIMIT 1) WHERE false"
        )
        .is_err(),
        "Int64 UNION Text scalar subquery must fail type compatibility check"
    );
    execute_sql(
        &engine,
        "CREATE TABLE ut_dbl (id BIGINT PRIMARY KEY, x DOUBLE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO ut_dbl VALUES (1, 1.5)").unwrap();
    let dbl_rows = query_rows(
        &engine,
        "SELECT 1 UNION ALL SELECT (SELECT * FROM (SELECT x FROM ut_dbl) d LIMIT 1) ORDER BY 1",
    );
    assert_eq!(
        dbl_rows,
        vec![vec![Value::float(1.0)], vec![Value::float(1.5)]],
        "Int64 UNION Float64 scalar subquery must widen to Float64"
    );

    // 6. Staged DDL op limit and DEFAULT constraint length cap bound StagedCatalog growth.
    let huge_def = "a".repeat(20 * 1024);
    assert!(
        execute_sql(
            &engine,
            &format!("CREATE TABLE big_def (id BIGINT PRIMARY KEY, c TEXT DEFAULT '{huge_def}')")
        )
        .is_err(),
        "oversized DEFAULT expression (>16 KiB) must be rejected"
    );
    execute_sql(
        &engine,
        "CREATE TABLE alt_cap (id BIGINT PRIMARY KEY, c0 BIGINT)",
    )
    .unwrap();
    let mut tx = engine.begin();
    let mut hit_cap = false;
    for i in 0..300 {
        let (from, to) = if i % 2 == 0 {
            ("c0", "c1")
        } else {
            ("c1", "c0")
        };
        match execute_sql_in_txn(
            &mut tx,
            &format!("ALTER TABLE alt_cap RENAME COLUMN {from} TO {to}"),
        ) {
            Ok(_) => {}
            Err(rizzdb_core::Error::TransactionTooLarge { .. }) => {
                hit_cap = true;
                break;
            }
            Err(e) => panic!("unexpected error on staged DDL cap: {e:?}"),
        }
    }
    assert!(hit_cap, "staged DDL loop must hit MAX_STAGED_DDL_OPS cap");
}

#[test]
fn verification_round3_p0_regressions() {
    use rizzdb_core::Value;
    use rizzdb_query::{QueryMemoryPool, execute_sql_in_txn, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(4276)), EngineConfig::default()).unwrap();

    // 1. Schema evolution: oversized CHECK hits CatalogExpr node cap; valid ColumnId-bound CHECK
    // survives RENAME COLUMN to a 100-byte name without text expansion; huge DEFAULT hits 16 KiB.
    let oversized_conds = vec!["x > 0"; 250].join(" AND ");
    assert!(
        matches!(
            execute_sql(
                &engine,
                &format!(
                    "CREATE TABLE evo_cap_over (id BIGINT PRIMARY KEY, x BIGINT CHECK ({oversized_conds}))"
                )
            ),
            Err(rizzdb_core::Error::InvalidSchema { .. })
        ),
        "CHECK exceeding MAX_CATALOG_EXPR_NODES must fail with InvalidSchema"
    );
    let valid_conds = vec!["x > 0"; 20].join(" AND ");
    execute_sql(
        &engine,
        &format!("CREATE TABLE evo_cap (id BIGINT PRIMARY KEY, x BIGINT CHECK ({valid_conds}))"),
    )
    .unwrap();
    let long_name = "c".repeat(100);
    execute_sql(
        &engine,
        &format!("ALTER TABLE evo_cap RENAME COLUMN x TO {long_name}"),
    )
    .expect("ColumnId-bound CHECK must survive RENAME COLUMN without SQL text expansion");
    assert!(
        matches!(
            execute_sql(&engine, "INSERT INTO evo_cap VALUES (1, -1)"),
            Err(rizzdb_core::Error::CheckViolation { .. })
        ),
        "renamed column CHECK must still be enforced"
    );
    let huge_def = "z".repeat(20 * 1024);
    assert!(
        matches!(
            execute_sql(
                &engine,
                &format!("ALTER TABLE evo_cap ADD COLUMN big TEXT DEFAULT '{huge_def}'")
            ),
            Err(rizzdb_core::Error::InvalidSchema { .. })
        ),
        "ADD COLUMN with >16 KiB default must fail with InvalidSchema"
    );
    execute_sql(&engine, "TRUNCATE TABLE evo_cap").unwrap();

    // 2. Doubling CTEs inside EXISTS must hit MAX_COLUMNS in SqlBinder instead of OOMing.
    let mut ctes = vec!["c0 AS (SELECT 1 AS a)".to_owned()];
    for i in 1..=27 {
        ctes.push(format!(
            "c{i} AS (SELECT * FROM c{} a, c{} b)",
            i - 1,
            i - 1
        ));
    }
    let doubling_sql = format!(
        "SELECT 1 WHERE EXISTS (WITH {} SELECT * FROM c27)",
        ctes.join(", ")
    );
    assert!(
        matches!(
            execute_sql(&engine, &doubling_sql),
            Err(rizzdb_core::Error::InvalidQuery { .. })
        ),
        "doubling CTEs exceeding MAX_COLUMNS inside EXISTS must fail with InvalidQuery"
    );

    // 3. LEFT SEMI/ANTI JOIN ON must apply float coercion using right-hand table column types.
    execute_sql(&engine, "CREATE TABLE sm_a (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sm_b (id BIGINT PRIMARY KEY, f DOUBLE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO sm_a VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO sm_b VALUES (1, NULL)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sm_a.id FROM sm_a LEFT SEMI JOIN sm_b \
             ON sm_a.id = sm_b.id AND COALESCE(sm_b.f, 1) / 2 = 0.5",
        ),
        vec![vec![Value::Int64(1)]],
        "LEFT SEMI JOIN ON must coerce COALESCE(b.f, 1) to Float64 before dividing by 2"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sm_a.id FROM sm_a LEFT ANTI JOIN sm_b \
             ON sm_a.id = sm_b.id AND COALESCE(sm_b.f, 1) / 2 = 0.5",
        ),
        Vec::<Vec<Value>>::new(),
        "LEFT ANTI JOIN ON must coerce COALESCE(b.f, 1) to Float64 before dividing by 2"
    );

    // 4. UNION untyped-NULL mask must resolve derived tables without colliding with same-named base tables.
    execute_sql(
        &engine,
        "CREATE TABLE sh1 (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT)",
    )
    .unwrap();
    assert!(
        execute_sql(
            &engine,
            "SELECT * FROM (SELECT CAST(NULL AS INT) AS x) sh1 UNION ALL SELECT 'hi'"
        )
        .is_err(),
        "derived table shadowing base table must preserve typed CAST(NULL AS INT) in UNION"
    );
    let union_rows = query_rows(
        &engine,
        "SELECT *, NULL FROM (SELECT 1 AS a) sh1 UNION ALL SELECT 1, 'hello' ORDER BY 2",
    );
    assert_eq!(
        union_rows,
        vec![
            vec![Value::Int32(1), Value::text("hello")],
            vec![Value::Int32(1), Value::Null],
        ],
        "derived table wildcard + untyped NULL must align column positions accurately in UNION"
    );

    // 5. FTS Top-K BM25 honors QueryMemoryPool on wide rows and falls back cleanly for OFFSET > 4096.
    execute_sql(
        &engine,
        "CREATE TABLE fts_wide (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_fts_wide ON fts_wide (body)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        let pad = "x".repeat(4_000);
        for i in 1..=320 {
            execute_sql_in_txn(
                &mut tx,
                &format!("INSERT INTO fts_wide VALUES ({i}, 'rust {pad}')"),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let tight_fts_pool = QueryMemoryPool::new(256 * 1024);
    let fts_err = {
        let st = tight_fts_pool.statement();
        let tx = engine.begin();
        st.run(&tx, || execute_sql_query(
                &tx,
                "SELECT id, body FROM fts_wide WHERE fts_match('rust') ORDER BY bm25() DESC LIMIT 320",
            ))
    };
    assert!(
        matches!(
            fts_err,
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })
        ),
        "FTS Top-K over wide rows must honor QueryMemoryPool, got {fts_err:?}"
    );
    assert_eq!(tight_fts_pool.used(), 0);
    let deep_offset = query_rows(
        &engine,
        "SELECT id FROM fts_wide WHERE fts_match('rust') ORDER BY bm25() DESC LIMIT 1 OFFSET 5000",
    );
    assert!(
        deep_offset.is_empty(),
        "FTS ORDER BY bm25() DESC with OFFSET > 4096 must fall back cleanly"
    );

    // 6. Chunked facet hydration must not double-charge QueryMemoryPool across final handoff.
    execute_sql(
        &engine,
        "CREATE TABLE fac_mem (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_fac_mem_cat ON fac_mem USING BITMAP (cat)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        let pad = "p".repeat(1_024);
        for i in 1..=60 {
            execute_sql_in_txn(
                &mut tx,
                &format!("INSERT INTO fac_mem VALUES ({i}, 'a', '{pad}')"),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let fac_pool = QueryMemoryPool::new(100 * 1024);
    let fac_res = {
        let st = fac_pool.statement();
        {
            let ro = engine.begin_read_only();
            st.run(&ro, || {
                execute_sql_query(&ro, "SELECT id, pad FROM fac_mem ORDER BY id ASC LIMIT 60")
            })
        }
    };
    assert!(
        fac_res.is_ok(),
        "SQL hydration at ~65% of pool limit must not double-charge, got {fac_res:?}"
    );
    assert_eq!(fac_pool.used(), 0);
}

#[test]
fn verification_round4_p0_regressions() {
    use rizzdb_core::Value;
    use rizzdb_query::{QueryMemoryPool, execute_sql_in_txn, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(4277)), EngineConfig::default()).unwrap();

    // 1. Cumulative AST height across subquery boundaries must be bounded by MAX_TREE_DEPTH.
    let chain = vec!["1"; 255].join(" + ");
    let e1 = format!("(SELECT 1) + {chain}");
    let e2 = format!("SELECT (SELECT {e1}) + {chain}");
    assert!(
        matches!(
            rizzdb_sql::parse(&e2),
            Err(rizzdb_core::Error::InvalidQuery { .. })
        ),
        "cumulative AST height across subquery boundaries must exceed MAX_TREE_DEPTH"
    );

    // 2. Total CTE count is bounded by MAX_CTES in parser.
    let mut ctes = vec!["c0 AS (SELECT 1 AS a)".to_owned()];
    for i in 1..=rizzdb_sql::limits::MAX_CTES {
        ctes.push(format!("c{i} AS (SELECT * FROM c0)"));
    }
    let too_many_ctes = format!("WITH {} SELECT * FROM c0", ctes.join(", "));
    assert!(
        matches!(
            rizzdb_sql::parse(&too_many_ctes),
            Err(rizzdb_core::Error::InvalidQuery { .. })
        ),
        "CTE count above MAX_CTES must fail with InvalidQuery"
    );

    // 3. Incremental JOIN ON scope: later JOIN columns must not break coercion in earlier JOIN ON.
    execute_sql(
        &engine,
        "CREATE TABLE jc_a (id BIGINT PRIMARY KEY, i BIGINT, flag BOOL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE jc_b (id BIGINT PRIMARY KEY, f DOUBLE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE jc_c (id BIGINT PRIMARY KEY, f DOUBLE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO jc_a VALUES (1, 1, TRUE)").unwrap();
    execute_sql(&engine, "INSERT INTO jc_b VALUES (1, 2.5)").unwrap();
    execute_sql(&engine, "INSERT INTO jc_c VALUES (1, 9.9)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT jc_a.id FROM jc_a \
             LEFT SEMI JOIN jc_b ON (CASE WHEN jc_a.flag THEN jc_a.i ELSE f END) / 2 > 0 \
             JOIN jc_c ON jc_a.id = jc_c.id",
        ),
        vec![vec![Value::Int64(1)]],
        "LEFT SEMI JOIN ON must coerce unqualified b.f unambiguously despite later JOIN c"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT jc_a.id FROM jc_a \
             LEFT ANTI JOIN jc_b ON (CASE WHEN jc_a.flag THEN jc_a.i ELSE f END) / 2 > 0 \
             JOIN jc_c ON jc_a.id = jc_c.id",
        ),
        Vec::<Vec<Value>>::new(),
        "LEFT ANTI JOIN ON must coerce unqualified b.f unambiguously despite later JOIN c"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT jc_a.id, jc_b.id FROM jc_a \
             LEFT JOIN jc_b ON (CASE WHEN jc_a.flag THEN jc_a.i ELSE f END) / 2 > 0 \
             JOIN jc_c ON jc_a.id = jc_c.id",
        ),
        vec![vec![Value::Int64(1), Value::Int64(1)]],
        "LEFT JOIN ON must coerce unqualified b.f unambiguously despite later JOIN c"
    );

    // 4. Facet ordered_ranges with wide TEXT index keys reads IDs only and honors cancellation.
    execute_sql(
        &engine,
        "CREATE TABLE wide_ix (id BIGINT PRIMARY KEY, k TEXT NOT NULL, cat TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX idx_wide_k ON wide_ix (k)").unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_wide_cat ON wide_ix USING BITMAP (cat)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        let pad = "k".repeat(2_000);
        for i in 1..=50 {
            execute_sql_in_txn(
                &mut tx,
                &format!("INSERT INTO wide_ix VALUES ({i}, '{i:04}_{pad}', 'c')"),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let tight = QueryMemoryPool::new(128 * 1024);
    let sql = "SELECT cat, COUNT(*) FROM wide_ix WHERE k >= '0000' GROUP BY cat";
    let ro = engine.begin_read_only();
    let res = tight
        .statement()
        .run(&ro, || execute_sql_query(&ro, sql))
        .unwrap()
        .to_rows();
    drop(ro);
    assert_eq!(res, vec![vec![Value::text("c"), Value::Int64(50)]]);
    assert_eq!(tight.used(), 0);

    let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cancelled = Arc::new(rizzdb_query::Statement::new().with_cancel_flag(flag));
    let ro = engine.begin_read_only();
    let cancel_res = cancelled.run(&ro, || execute_sql_query(&ro, sql));
    assert!(
        matches!(cancel_res, Err(rizzdb_core::Error::QueryCancelled { .. })),
        "ordered-index range aggregate must honor the statement's cancellation"
    );
}

#[test]
fn fts_unified_intersection_ordered_stop_counts_and_facets_parity() {
    use super::wait_ordered_indexes_ready;
    use rizzdb_query::execute_sql_in_txn;
    for storage in ["column", "row"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(6640 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        for tbl in ["docs", "docs_plain"] {
            execute_sql(
                &e,
                &format!(
                    "CREATE TABLE {tbl} (
                        id BIGINT PRIMARY KEY,
                        grp BIGINT NOT NULL,
                        maker TEXT NOT NULL,
                        stock BIGINT NOT NULL,
                        score BIGINT NOT NULL,
                        label TEXT NOT NULL,
                        attrs JSON
                    ) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
            execute_sql(
                &e,
                &format!("CREATE INDEX idx_{tbl}_fts ON {tbl} USING FULLTEXT (label)"),
            )
            .unwrap();
        }
        // Only `docs` gets bitmap, banded bitmap, ordered, and JSON-bitmap indexes.
        execute_sql(&e, "CREATE INDEX idx_docs_grp ON docs USING BITMAP (grp)").unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_docs_maker ON docs USING BITMAP (maker)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_docs_stock ON docs USING BITMAP (stock BANDS (1, 10, 20, 50))",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_docs_score ON docs USING ORDERED (score, id)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_docs_attrs ON docs USING BITMAP (attrs)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&e, "docs");

        let mut rows_sql = Vec::new();
        for i in 1_i64..=2_000 {
            let grp = (i % 4) + 1;
            let maker = match i % 5 {
                0 => "Alpha",
                1 => "Beta",
                2 => "Gamma",
                3 => "Delta",
                _ => "Omega",
            };
            let stock = (i * 9) % 80;
            let score = (i * 17) % 25;
            let label = match i % 6 {
                0 => format!("Pro Laptop Ultra {i}"),
                1 => format!("Pro Studio Workstation {i}"),
                2 => format!("Air Slim Notebook {i}"),
                3 => format!("Pro Mini Compact {i}"),
                4 => format!("Gaming Tower Pro {i}"),
                _ => format!("Budget Tablet {i}"),
            };
            let attrs = match i % 5 {
                0 => "NULL".to_owned(),
                1 => r#"JSON '{"cpu":"M3","touch":true}'"#.to_owned(),
                2 => r#"JSON '{"cpu":"M3","touch":false}'"#.to_owned(),
                3 => r#"JSON '{"cpu":"i7","touch":true}'"#.to_owned(),
                _ => r#"JSON '{"cpu":"Ryzen","touch":false}'"#.to_owned(),
            };
            rows_sql.push(format!(
                "({i}, {grp}, '{maker}', {stock}, {score}, '{label}', {attrs})"
            ));
        }
        let values = rows_sql.join(",");
        for tbl in ["docs", "docs_plain"] {
            execute_sql(&e, &format!("INSERT INTO {tbl} VALUES {values}")).unwrap();
        }
        e.checkpoint_flushing().unwrap();

        let queries: &[(&str, Option<&str>)] = &[
            (
                "SELECT id, label, score FROM {t} WHERE fts_match('pro') AND grp = 1 ORDER BY score DESC, id DESC LIMIT 6",
                Some("OrderedIndex idx_docs_score"),
            ),
            (
                "SELECT id, label, score FROM {t} WHERE fts_match('pro') AND grp = 1 ORDER BY score DESC, id ASC LIMIT 6 OFFSET 3",
                None,
            ),
            (
                "SELECT id, label, score FROM {t} WHERE fts_match('pro') ORDER BY score DESC, id DESC LIMIT 8",
                Some("OrderedIndex idx_docs_score"),
            ),
            (
                "SELECT id, attrs->>'cpu', score FROM {t} WHERE fts_match('pro') AND grp = 1 ORDER BY score DESC, id DESC LIMIT 6",
                Some("OrderedIndex idx_docs_score"),
            ),
            (
                "SELECT id, label, score FROM {t} WHERE fts_match('pro') AND grp = 1 AND label LIKE 'Pro%' ORDER BY score DESC, id DESC LIMIT 5",
                None,
            ),
            (
                "SELECT id, label, bm25() FROM {t} WHERE fts_match('pro') AND grp = 1 ORDER BY bm25() DESC, id ASC LIMIT 8",
                None,
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE fts_match('pro')",
                Some("FtsIndexScan docs"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE fts_match('pro') AND grp = 1",
                Some("FtsIndexScan docs + BitmapScan"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE fts_match('pro') AND stock <= 20",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT maker, COUNT(*) FROM {t} WHERE fts_match('pro') AND grp = 1 GROUP BY maker ORDER BY maker ASC",
                Some("BitmapFacetAggregate docs"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE fts_match('pro') AND grp = 1 GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate docs"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE fts_match('nonexistentterm') AND grp = 1 GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate docs"),
            ),
        ];

        // 1. Committed snapshot parity + EXPLAIN checks.
        let ro = e.begin();
        for (tpl, expected_plan) in queries {
            let q_idx = tpl.replace("{t}", "docs");
            let q_plain = tpl.replace("{t}", "docs_plain");
            let a = rizzdb_query::execute_sql_query_with_stats(&ro, &q_idx)
                .unwrap_or_else(|err| panic!("failed {q_idx}: {err}"))
                .0
                .to_rows();
            let b = rizzdb_query::execute_sql_query_with_stats(&ro, &q_plain)
                .unwrap()
                .0
                .to_rows();
            assert_eq!(a, b, "storage={storage} committed mismatch on: {q_idx}");
            if let Some(want) = expected_plan {
                let plan_text = match execute_sql(&e, &format!("EXPLAIN {q_idx}")).unwrap() {
                    SqlResult::Explain(p) => p,
                    other => panic!("expected Explain, got {other:?}"),
                };
                assert!(
                    plan_text.contains(want),
                    "storage={storage} expected `{want}` in EXPLAIN for `{q_idx}`, got:\n{plan_text}"
                );
            }
        }

        // 2. Uncommitted own-write overlay (INSERT, UPDATE, DELETE) + MVCC isolation for `ro`.
        let mut rw = e.begin();
        for tbl in ["docs", "docs_plain"] {
            execute_sql_in_txn(
                &mut rw,
                &format!(
                    "INSERT INTO {tbl} VALUES
                        (9001, 1, 'Alpha', 5, 99, 'Pro Extreme Edition', JSON '{{\"cpu\":\"M4\",\"touch\":true}}'),
                        (9002, 1, 'Beta', 15, 99, 'Air Basic NonMatch', JSON '{{\"cpu\":\"M4\",\"touch\":false}}')"
                ),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!("UPDATE {tbl} SET score = 98, maker = 'Omega', attrs = JSON '{{\"cpu\":\"M4\",\"touch\":true}}' WHERE id = 4"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!("DELETE FROM {tbl} WHERE id IN (1, 12, 24)"),
            )
            .unwrap();
        }
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "docs");
            let q_plain = tpl.replace("{t}", "docs_plain");
            let a = match execute_sql_in_txn(&mut rw, &q_idx).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected query, got {other:?}"),
            };
            let b = match execute_sql_in_txn(&mut rw, &q_plain).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected query, got {other:?}"),
            };
            assert_eq!(
                a, b,
                "storage={storage} uncommitted overlay mismatch on: {q_idx}"
            );
        }
        rw.commit().unwrap();

        // Older snapshot `ro` remains isolated.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "docs");
            let q_plain = tpl.replace("{t}", "docs_plain");
            let a = rizzdb_query::execute_sql_query_with_stats(&ro, &q_idx)
                .unwrap()
                .0
                .to_rows();
            let b = rizzdb_query::execute_sql_query_with_stats(&ro, &q_plain)
                .unwrap()
                .0
                .to_rows();
            assert_eq!(
                a, b,
                "storage={storage} older snapshot mismatch on: {q_idx}"
            );
        }
        drop(ro);

        // Fresh snapshot post-commit parity.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "docs");
            let q_plain = tpl.replace("{t}", "docs_plain");
            assert_eq!(
                query_rows(&e, &q_idx),
                query_rows(&e, &q_plain),
                "storage={storage} post-commit mismatch on: {q_idx}"
            );
        }
    }
}
