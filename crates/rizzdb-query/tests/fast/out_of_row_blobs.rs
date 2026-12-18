//! End-to-end SQL tests over out-of-row values (`ADR-0089`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

fn query_rows(engine: &Engine, sql: &str) -> Vec<Vec<Value>> {
    match execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}")) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

#[test]
fn sql_end_to_end_out_of_row_text_json_bytes_indexes_sort_group_join_reopen() {
    let vfs = Arc::new(SimVfs::new(9201));
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Column,
        inline_value_threshold: 128,
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;

    let engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, body TEXT, meta JSON)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE tags (doc_id BIGINT PRIMARY KEY, label TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX ix_docs_body ON docs (body)").unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX ix_docs_meta ON docs USING BITMAP (meta)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX ix_docs_fts ON docs USING FULLTEXT (body)",
    )
    .unwrap();

    let body1 = format!("quasar {}", "a".repeat(6_000));
    let body2 = format!("pulsar {}", "b".repeat(8_000));
    let body3 = format!("magnetar {}", "c".repeat(5_000));
    let meta1 = format!("{{\"tier\":\"gold\",\"pad\":\"{}\"}}", "x".repeat(500));
    let meta2 = format!("{{\"tier\":\"silver\",\"pad\":\"{}\"}}", "y".repeat(500));
    let meta3 = format!("{{\"tier\":\"gold\",\"pad\":\"{}\"}}", "z".repeat(500));

    execute_sql(
        &engine,
        &format!(
            "INSERT INTO docs VALUES \
             (1, 'astro', '{body1}', JSON '{meta1}'), \
             (2, 'astro', '{body2}', JSON '{meta2}'), \
             (3, 'radio', '{body3}', JSON '{meta3}')"
        ),
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO tags VALUES (1, 'featured'), (2, 'archive'), (3, 'featured')",
    )
    .unwrap();

    // Update a small column without touching the large blobs.
    execute_sql(&engine, "UPDATE docs SET cat = 'deep' WHERE id = 2").unwrap();

    let verify = |eng: &Engine| {
        // Unprojected count / aggregation
        let agg = query_rows(
            eng,
            "SELECT cat, COUNT(*) FROM docs GROUP BY cat ORDER BY cat",
        );
        assert_eq!(
            agg,
            vec![
                vec![Value::text("astro"), Value::Int64(1)],
                vec![Value::text("deep"), Value::Int64(1)],
                vec![Value::text("radio"), Value::Int64(1)],
            ]
        );

        // Filtered projection + ORDER BY over blob column
        let ordered = query_rows(
            eng,
            "SELECT id, LENGTH(body) FROM docs WHERE id >= 1 ORDER BY body DESC",
        );
        assert_eq!(
            ordered,
            vec![
                vec![Value::Int64(1), Value::Int64(body1.len() as i64)],
                vec![Value::Int64(2), Value::Int64(body2.len() as i64)],
                vec![Value::Int64(3), Value::Int64(body3.len() as i64)],
            ]
        );

        // Join carrying large blob columns
        let joined = query_rows(
            eng,
            "SELECT d.id, t.label, d.body FROM docs d JOIN tags t ON d.id = t.doc_id \
             WHERE t.label = 'featured' ORDER BY d.id",
        );
        assert_eq!(joined.len(), 2);
        assert_eq!(joined[0][2], Value::text(&body1));
        assert_eq!(joined[1][2], Value::text(&body3));

        // JSON filter + FTS search on out-of-row blobs
        let jrows = query_rows(
            eng,
            "SELECT id FROM docs WHERE meta->>'tier' = 'gold' ORDER BY id",
        );
        assert_eq!(jrows, vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]);

        let fts = query_rows(eng, "SELECT id FROM docs WHERE fts_match('pulsar')");
        assert_eq!(fts, vec![vec![Value::Int64(2)]]);
    };

    verify(&engine);
    drop(engine);

    // Reopen from WAL + `.blb` files and verify everything again.
    let reopened = Engine::open(vfs, cfg).unwrap();
    verify(&reopened);
}
