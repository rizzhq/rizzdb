//! Integration tests for `Session::read_at`, `Session::sync`, and unified `DatabaseMetrics`.

use rizzdb::{Database, DatabaseConfig, Error, Timestamp};

#[test]
fn session_and_connection_read_at_time_travel() -> rizzdb::Result<()> {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..DatabaseConfig::default()
    })?;
    db.execute("CREATE TABLE accounts (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL)")?;
    db.execute("CREATE INDEX idx_accounts_balance ON accounts USING BITMAP (balance BANDS (150))")?;

    let mut conn = db.connect();
    conn.begin()?;
    conn.execute("INSERT INTO accounts VALUES (1, 100)")?;
    let ts1 = conn.commit_ts()?.expect("non-empty commit returns ts");

    // Hold a read pin at ts1 so GC cannot prune v1 while we write v2.
    let session = db.session();
    let pin = session.read_at(ts1)?;

    conn.begin()?;
    conn.execute("UPDATE accounts SET balance = 250 WHERE id = 1")?;
    let ts2 = conn.commit_ts()?.expect("update commit returns ts");
    assert!(ts2 > ts1);

    // Historical reads see v1; current reads see v2.
    let at_ts1 = conn.read_at(ts1, "SELECT balance FROM accounts WHERE id = 1")?;
    assert_eq!(at_ts1.row(0).get_i64("balance")?, Some(100));

    let db_at_ts1 = db.query_at(ts1, "SELECT balance FROM accounts WHERE id = 1")?;
    assert_eq!(db_at_ts1.row(0).get_i64("balance")?, Some(100));

    let (stats_rows_ts1, stats_ts1) =
        db.query_at_with_stats(ts1, "SELECT balance FROM accounts WHERE id = 1")?;
    assert_eq!(stats_rows_ts1.row(0).get_i64("balance")?, Some(100));
    assert!(!stats_ts1.plan.is_empty());

    let cnt_ts1 = db.query_at(
        ts1,
        "SELECT COUNT(*) AS cnt FROM accounts WHERE balance < 150",
    )?;
    assert_eq!(cnt_ts1.row(0).get_i64("cnt")?, Some(1));
    let cnt_ts2 = db.query_at(
        ts2,
        "SELECT COUNT(*) AS cnt FROM accounts WHERE balance < 150",
    )?;
    assert_eq!(cnt_ts2.row(0).get_i64("cnt")?, Some(0));

    let at_ts2 = conn.read_at(ts2, "SELECT balance FROM accounts WHERE id = 1")?;
    assert_eq!(at_ts2.row(0).get_i64("balance")?, Some(250));

    // Future timestamp beyond visible_ts is rejected.
    let future = Timestamp::new(db.visible_ts().get() + 100);
    assert!(session.read_at(future).is_err());

    drop(pin);
    drop(conn);
    db.close()?;

    // After close, Session::read_at and Session::sync return Error::Closed.
    assert!(matches!(session.read_at(ts1), Err(Error::Closed)));
    assert!(matches!(session.sync(), Err(Error::Closed)));
    Ok(())
}

#[test]
fn session_and_connection_sync_advances_durable_ts() -> rizzdb::Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded())?;
    db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, label TEXT NOT NULL)")?;
    db.execute("INSERT INTO items VALUES (1, 'alpha')")?;

    let conn = db.connect();
    let vis = conn.visible_ts();
    let durable_conn = conn.sync()?;
    let durable_db = db.sync()?;
    let durable_sess = db.session().sync()?;

    assert!(durable_conn >= vis);
    assert!(durable_db >= vis);
    assert!(durable_sess >= vis);

    let m = db.metrics();
    assert_eq!(m.engine.durable_ts, durable_db);
    assert!(m.engine.wal_appended_bytes > 0);
    assert!(m.engine.wal_retained_bytes > 0);

    drop(conn);
    db.close()?;
    Ok(())
}

#[test]
fn unified_metrics_snapshot_prometheus_and_json() -> rizzdb::Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            query_memory_limit: Some(16 * 1024 * 1024),
            ..DatabaseConfig::embedded()
        },
    )?;
    db.execute("CREATE TABLE metrics_t (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)")?;
    db.execute("INSERT INTO metrics_t VALUES (1, 10), (2, 20), (3, 30)")?;
    db.checkpoint()?;

    // Open a read-write transaction and observe pin counts in metrics.
    let mut conn = db.connect();
    conn.begin()?;
    let during_txn = conn.metrics();
    assert_eq!(during_txn.engine.retention.ages.read_write.count, 1);
    assert_eq!(during_txn.query_memory_limit_bytes, Some(16 * 1024 * 1024));
    assert!(during_txn.engine.wal_appended_bytes > 0);
    assert!(during_txn.engine.wal_segment_size > 0);
    assert!(during_txn.engine.lsm.flushes >= 1);
    conn.rollback()?;

    let after_rollback = db.metrics();
    assert_eq!(after_rollback.engine.retention.ages.read_write.count, 0);

    // Prometheus exposition format checks.
    let prom = after_rollback.to_prometheus();
    for expected in [
        "# TYPE rizzdb_assigned_ts gauge",
        "# TYPE rizzdb_durable_ts gauge",
        "# TYPE rizzdb_visible_ts gauge",
        "# TYPE rizzdb_wal_appended_bytes_total counter",
        "# TYPE rizzdb_wal_retained_bytes gauge",
        "# TYPE rizzdb_gc_passes_total counter",
        "# TYPE rizzdb_gc_versions_removed_total counter",
        "# TYPE rizzdb_lsm_flushes_total counter",
        "# TYPE rizzdb_lsm_max_open_runs gauge",
        "# TYPE rizzdb_lsm_memtable_bytes gauge",
        "# TYPE rizzdb_lsm_write_buffer_bytes gauge",
        "# TYPE rizzdb_block_cache_hits_total counter",
        "# TYPE rizzdb_block_cache_capacity_bytes gauge",
        "# TYPE rizzdb_index_representation_bytes gauge",
        "# TYPE rizzdb_query_memory_used_bytes gauge",
        "rizzdb_query_memory_limit_bytes 16777216",
        "# TYPE rizzdb_memory_share_bytes gauge",
        "rizzdb_memory_share_bytes{class=\"index_delta\"}",
        "rizzdb_memory_share_bytes{class=\"query\"} 16777216",
    ] {
        assert!(
            prom.contains(expected),
            "prometheus output missing {expected:?}:\n{prom}"
        );
    }
    assert!(after_rollback.engine.block_cache.capacity_bytes > 0);
    assert!(after_rollback.engine.lsm.write_buffer_bytes > 0);
    assert!(after_rollback.engine.lsm.max_open_runs > 0);

    // JSON output checks.
    let json = after_rollback.to_json();
    assert!(json.starts_with('{') && json.ends_with('}'));
    for key in [
        "\"timestamps\":",
        "\"wal\":",
        "\"retained_bytes\":",
        "\"gc_passes\":",
        "\"lsm\":",
        "\"max_open_runs\":",
        "\"write_buffer_bytes\":",
        "\"block_cache\":",
        "\"capacity_bytes\":",
        "\"indexes\":",
        "\"query_memory\":{\"used_bytes\":0,\"limit_bytes\":16777216}",
    ] {
        assert!(json.contains(key), "json output missing {key:?}:\n{json}");
    }

    drop(conn);
    db.close()?;
    Ok(())
}

#[test]
fn embedded_connection_sql_transactions_and_savepoints() -> rizzdb::Result<()> {
    use rizzdb::Value;
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })?;
    db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, v BIGINT NOT NULL CHECK (v >= 0))")?;

    let mut conn = db.connect();

    // Transaction control outside active transaction returns NoActiveTransaction.
    assert!(matches!(
        conn.commit(),
        Err(rizzdb::Error::NoActiveTransaction)
    ));
    assert!(matches!(
        conn.rollback(),
        Err(rizzdb::Error::NoActiveTransaction)
    ));
    assert!(matches!(
        conn.execute("SAVEPOINT sp1"),
        Err(rizzdb::Error::NoActiveTransaction)
    ));
    assert!(matches!(
        conn.execute("ROLLBACK TO SAVEPOINT sp1"),
        Err(rizzdb::Error::NoActiveTransaction)
    ));

    // SQL BEGIN / SAVEPOINT / nested SAVEPOINT / ROLLBACK TO / repeated ROLLBACK TO / RELEASE / COMMIT.
    conn.execute("BEGIN")?;
    assert!(conn.in_transaction());
    conn.execute("INSERT INTO items VALUES (1, 10)")?;
    conn.execute("SAVEPOINT s1")?;
    conn.execute("INSERT INTO items VALUES (2, 20)")?;
    conn.execute("SAVEPOINT s2")?;
    conn.execute("INSERT INTO items VALUES (3, 30)")?;

    // Roll back inner savepoint s2; row 3 gone, rows 1 and 2 remain.
    conn.execute("ROLLBACK TO SAVEPOINT s2")?;
    assert_eq!(conn.query("SELECT id FROM items ORDER BY id")?.len(), 2);

    // s2 remains active after ROLLBACK TO; insert again and roll back to s1 (which discards s2 too).
    conn.execute("INSERT INTO items VALUES (4, 40)")?;
    conn.execute("ROLLBACK TO s1")?;
    assert_eq!(conn.query("SELECT id FROM items ORDER BY id")?.len(), 1);
    assert!(matches!(
        conn.execute("RELEASE SAVEPOINT s2"),
        Err(rizzdb::Error::InvalidSavepoint { .. })
    ));

    // Shadowed savepoint name targets most recent savepoint.
    conn.execute("INSERT INTO items VALUES (5, 50)")?;
    conn.savepoint("s1")?;
    conn.execute("INSERT INTO items VALUES (6, 60)")?;
    conn.rollback_to_savepoint("s1")?;
    assert_eq!(
        conn.query("SELECT id FROM items ORDER BY id")?.into_raw(),
        vec![vec![Value::Int64(1)], vec![Value::Int64(5)]]
    );

    // Release inner s1 then release outer s1, then COMMIT.
    conn.release_savepoint("s1")?;
    conn.execute("RELEASE SAVEPOINT s1")?;
    conn.execute("COMMIT")?;
    assert!(!conn.in_transaction());

    // Committed rows visible on Database handle; SQL ROLLBACK discards writes.
    assert_eq!(
        db.query("SELECT id FROM items ORDER BY id")?.into_raw(),
        vec![vec![Value::Int64(1)], vec![Value::Int64(5)]]
    );
    conn.execute("BEGIN")?;
    conn.execute("INSERT INTO items VALUES (7, 70)")?;
    conn.execute("ROLLBACK")?;
    assert!(!conn.in_transaction());
    assert_eq!(db.query("SELECT id FROM items ORDER BY id")?.len(), 2);

    drop(conn);
    db.close()?;
    Ok(())
}

#[test]
fn embedded_quoted_savepoint_case_identity_row_and_column() -> rizzdb::Result<()> {
    use rizzdb::Value;
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded())?;
        let mut conn = db.connect();
        let mut obs = db.connect();
        for layout in ["row", "column"] {
            let t = format!("emb_sp_{layout}");
            db.execute(&format!(
                "CREATE TABLE {t} (id BIGINT PRIMARY KEY) WITH (storage = '{layout}')"
            ))?;

            // Distinct quoted names "A" and "a", plus escaped quote.
            conn.execute("BEGIN")?;
            conn.execute(&format!("INSERT INTO {t} VALUES (1)"))?;
            conn.execute(r#"SAVEPOINT "A""#)?;
            conn.execute(&format!("INSERT INTO {t} VALUES (2)"))?;
            conn.execute(r#"SAVEPOINT "a""#)?;
            conn.execute(&format!("INSERT INTO {t} VALUES (3)"))?;
            conn.execute(r#"ROLLBACK TO "A""#)?;
            conn.execute(r#"SAVEPOINT "q""X""#)?;
            conn.execute(&format!("INSERT INTO {t} VALUES (4)"))?;
            conn.execute(r#"ROLLBACK TO "q""X""#)?;
            conn.execute(r#"RELEASE "q""X""#)?;
            conn.execute(&format!("INSERT INTO {t} VALUES (5)"))?;
            conn.execute("COMMIT")?;
            assert_eq!(
                obs.query(&format!("SELECT id FROM {t} ORDER BY id"))?
                    .into_raw(),
                vec![vec![Value::Int64(1)], vec![Value::Int64(5)]]
            );

            // Unquoted A and a shadow one another; mixed SAVEPOINT A / ROLLBACK TO "a" matches.
            conn.execute("BEGIN")?;
            conn.execute(&format!("INSERT INTO {t} VALUES (6)"))?;
            conn.execute("SAVEPOINT A")?;
            conn.execute(&format!("INSERT INTO {t} VALUES (7)"))?;
            conn.execute("SAVEPOINT a")?;
            conn.execute(&format!("INSERT INTO {t} VALUES (8)"))?;
            conn.execute(r#"ROLLBACK TO "a""#)?;
            conn.execute("COMMIT")?;
            assert_eq!(
                obs.query(&format!("SELECT id FROM {t} ORDER BY id"))?
                    .into_raw(),
                vec![
                    vec![Value::Int64(1)],
                    vec![Value::Int64(5)],
                    vec![Value::Int64(6)],
                    vec![Value::Int64(7)],
                ]
            );
        }
        drop(conn);
        drop(obs);
        db.close()?;
    }

    let db = Database::open_with(dir.path(), DatabaseConfig::embedded())?;
    for layout in ["row", "column"] {
        assert_eq!(
            db.query(&format!("SELECT id FROM emb_sp_{layout} ORDER BY id"))?
                .into_raw(),
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(5)],
                vec![Value::Int64(6)],
                vec![Value::Int64(7)],
            ]
        );
    }
    db.close()?;
    Ok(())
}

#[test]
fn embedded_insert_returning_error_rolls_back_in_open_transaction() -> rizzdb::Result<()> {
    use rizzdb::Value;
    let db = Database::in_memory()?;
    let mut conn = db.connect();

    for layout in ["row", "column"] {
        let t = format!("ins_ret_atom_{layout}");
        db.execute(&format!(
            "CREATE TABLE {t} (id BIGINT PRIMARY KEY, v BIGINT NOT NULL) WITH (storage = '{layout}')"
        ))?;

        conn.begin()?;
        conn.execute(&format!("INSERT INTO {t} VALUES (1, 10)"))?;

        // Single-row INSERT ... RETURNING failing mid-RETURNING must roll back the inserted row.
        assert!(
            conn.query(&format!("INSERT INTO {t} VALUES (2, 20) RETURNING 1 / 0"))
                .is_err(),
            "{layout}: division by zero in RETURNING must error"
        );
        assert_eq!(
            conn.query(&format!("SELECT id, v FROM {t} ORDER BY id"))?
                .into_raw(),
            vec![vec![Value::Int64(1), Value::Int64(10)]],
            "{layout}: failed single-row INSERT ... RETURNING must not leave row 2 in open txn"
        );

        // Re-inserting key 2 in the same transaction must succeed cleanly.
        let ret = conn
            .query(&format!("INSERT INTO {t} VALUES (2, 25) RETURNING id, v"))?
            .into_raw();
        assert_eq!(ret, vec![vec![Value::Int64(2), Value::Int64(25)]]);

        // Multi-row INSERT ... RETURNING failing on row 2 must roll back both rows.
        assert!(
            conn.query(&format!(
                "INSERT INTO {t} VALUES (3, 30), (4, 40) \
                 RETURNING CASE WHEN id = 4 THEN 1 / 0 ELSE id END"
            ))
            .is_err(),
            "{layout}: failing multi-row INSERT ... RETURNING must error"
        );
        assert_eq!(
            conn.query(&format!("SELECT id, v FROM {t} ORDER BY id"))?
                .into_raw(),
            vec![
                vec![Value::Int64(1), Value::Int64(10)],
                vec![Value::Int64(2), Value::Int64(25)],
            ],
            "{layout}: failed multi-row INSERT ... RETURNING must roll back all partial writes"
        );

        conn.commit()?;
        assert_eq!(
            db.query(&format!("SELECT id, v FROM {t} ORDER BY id"))?
                .into_raw(),
            vec![
                vec![Value::Int64(1), Value::Int64(10)],
                vec![Value::Int64(2), Value::Int64(25)],
            ]
        );
    }

    drop(conn);
    db.close()?;
    Ok(())
}

#[test]
fn embedded_connection_transactional_ddl_rollback_savepoint_and_commit() -> rizzdb::Result<()> {
    use rizzdb::Value;
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded())?;
        let mut conn = db.connect();

        for (layout, with_clause) in [("row", ""), ("column", " WITH (storage = 'column')")] {
            let t = format!("emb_t_{layout}");
            conn.execute(&format!(
                "CREATE TABLE {t} (id BIGINT PRIMARY KEY, v BIGINT){with_clause}"
            ))?;
            conn.execute(&format!("INSERT INTO {t} VALUES (1, 10)"))?;

            // BEGIN; DROP TABLE; ROLLBACK -> table and data remain intact.
            conn.execute("BEGIN")?;
            conn.execute(&format!("DROP TABLE {t}"))?;
            assert!(conn.query(&format!("SELECT * FROM {t}")).is_err());
            conn.execute("ROLLBACK")?;
            assert_eq!(
                conn.query(&format!("SELECT id, v FROM {t}"))?.into_raw(),
                vec![vec![Value::Int64(1), Value::Int64(10)]]
            );

            // BEGIN; CREATE TABLE + INSERT + SAVEPOINT + ALTER/DROP + ROLLBACK TO + COMMIT.
            let t2 = format!("emb_t2_{layout}");
            let t3 = format!("emb_t3_{layout}");
            conn.execute("BEGIN")?;
            conn.execute(&format!(
                "CREATE TABLE {t2} (id BIGINT PRIMARY KEY, v BIGINT){with_clause}"
            ))?;
            conn.execute(&format!("INSERT INTO {t2} VALUES (10, 100)"))?;
            conn.execute("SAVEPOINT s1")?;
            conn.execute(&format!(
                "CREATE TABLE {t3} (id BIGINT PRIMARY KEY){with_clause}"
            ))?;
            conn.execute(&format!(
                "ALTER TABLE {t2} ADD COLUMN extra BIGINT DEFAULT 5"
            ))?;
            conn.execute(&format!("DROP TABLE {t}"))?;
            conn.execute("ROLLBACK TO SAVEPOINT s1")?;
            conn.execute("COMMIT")?;

            assert_eq!(
                conn.query(&format!("SELECT id, v FROM {t}"))?.into_raw(),
                vec![vec![Value::Int64(1), Value::Int64(10)]]
            );
            assert_eq!(
                conn.query(&format!("SELECT id, v FROM {t2}"))?.into_raw(),
                vec![vec![Value::Int64(10), Value::Int64(100)]]
            );
            assert!(conn.query(&format!("SELECT extra FROM {t2}")).is_err());
            assert!(conn.query(&format!("SELECT * FROM {t3}")).is_err());
        }

        drop(conn);
        db.close()?;
    }

    // Reopen and confirm committed mixed DDL+DML survived recovery.
    let db = Database::open_with(dir.path(), DatabaseConfig::embedded())?;
    for layout in ["row", "column"] {
        assert_eq!(
            db.query(&format!("SELECT id, v FROM emb_t2_{layout}"))?
                .into_raw(),
            vec![vec![Value::Int64(10), Value::Int64(100)]]
        );
        assert!(db.query(&format!("SELECT * FROM emb_t3_{layout}")).is_err());
    }
    db.close()?;
    Ok(())
}

#[test]
#[allow(clippy::disallowed_methods)] // multi-threaded autocommit lock-wait contention test
fn embedded_autocommit_locking_select_dml_retry_atomic_truncate_and_seq_state() -> rizzdb::Result<()>
{
    use std::time::Duration;

    use rizzdb::{SqlResult, Value};

    let db = std::sync::Arc::new(Database::in_memory()?);
    db.execute("CREATE TABLE items (id SERIAL PRIMARY KEY, v INT)")?;
    db.execute("INSERT INTO items (v) VALUES (10), (20)")?;

    // 1. Autocommit SELECT ... FOR UPDATE (including Database::query, PreparedStatement::query,
    //    CTE, and EXPLAIN ANALYZE) succeeds instead of failing with read-only 25006.
    let SqlResult::Query(rs) = db.execute("SELECT id, v FROM items WHERE id = 1 FOR UPDATE")?
    else {
        panic!("expected query result");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int32(1), Value::Int32(10)]]);
    assert_eq!(
        db.query("SELECT id, v FROM items WHERE id = 1 FOR UPDATE")?
            .into_raw(),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );
    let prep_lock = db.prepare("SELECT id, v FROM items WHERE id = $1 FOR UPDATE")?;
    assert_eq!(
        prep_lock.query(&[Value::Int32(1)])?.into_raw(),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );
    assert_eq!(
        db.query(
            "WITH c AS (SELECT id, v FROM items WHERE id = 1 FOR UPDATE) SELECT id, v FROM c"
        )?
        .into_raw(),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );
    assert!(matches!(
        db.execute("EXPLAIN ANALYZE SELECT id, v FROM items WHERE id = 1 FOR UPDATE")?,
        SqlResult::Explain(_)
    ));

    let mut conn = db.connect();
    let rows = conn.query("SELECT id, v FROM items WHERE id = 2 FOR SHARE")?;
    assert_eq!(
        rows.into_raw(),
        vec![vec![Value::Int32(2), Value::Int32(20)]]
    );

    // 2. Concurrent autocommit DML via Database::execute and Connection::execute serializes
    //    hot-row increments via ADR-0082 lock-wait retries with zero lost updates.
    const WRITERS: usize = 4;
    const ITERS: usize = 12;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));
    let mut handles = Vec::new();
    for w in 0..WRITERS {
        let db_w = std::sync::Arc::clone(&db);
        let b = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut c = db_w.connect();
            b.wait();
            for i in 0..ITERS {
                if (w + i) % 2 == 0 {
                    db_w.execute("UPDATE items SET v = v + 1 WHERE id = 1")
                        .expect("Database::execute autocommit retry");
                } else {
                    c.execute("UPDATE items SET v = v + 1 WHERE id = 1")
                        .expect("Connection::execute autocommit retry");
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("join writer");
    }
    assert_eq!(
        db.query("SELECT v FROM items WHERE id = 1")?.into_raw(),
        vec![vec![Value::Int32(10 + (WRITERS * ITERS) as i32)]]
    );

    // 2b. Embedded Connection: a failing first statement inside BEGIN marks snapshot_used so
    //     statement 2 cannot silently advance the snapshot on a subsequent lock-wait conflict.
    let mut holder = db.connect();
    holder.begin()?;
    holder.execute("UPDATE items SET v = 200 WHERE id = 1")?;

    conn.begin()?;
    assert!(conn.execute("SELECT 1 / 0 FROM items").is_err());
    holder.commit()?;
    let conflict = conn.execute("UPDATE items SET v = 201 WHERE id = 1");
    assert!(
        matches!(conflict, Err(rizzdb::Error::WriteConflict { .. })),
        "failing first statement must forbid fresh-snapshot retry, got {conflict:?}"
    );
    conn.rollback()?;

    // 3. TRUNCATE ... RESTART IDENTITY empties the table and resets the owned sequence atomically.
    db.execute("TRUNCATE TABLE items RESTART IDENTITY")?;
    db.execute("INSERT INTO items (v) VALUES (99)")?;
    assert_eq!(
        db.query("SELECT id, v FROM items")?.into_raw(),
        vec![vec![Value::Int32(1), Value::Int32(99)]]
    );

    // 4. Database::execute_with_timeout and PreparedStatement preserve currval/lastval seq_state.
    db.execute("CREATE SEQUENCE s_emb START 50")?;
    let next_stmt = db.prepare("SELECT nextval('s_emb')")?;
    let curr_stmt = db.prepare("SELECT currval('s_emb')")?;
    let r1 = next_stmt.query(&[])?;
    assert_eq!(r1.into_raw(), vec![vec![Value::Int64(50)]]);
    assert_eq!(
        curr_stmt.query(&[])?.into_raw(),
        vec![vec![Value::Int64(50)]]
    );
    let SqlResult::Query(rs_to) =
        db.execute_with_timeout("SELECT lastval()", Some(Duration::from_secs(5)))?
    else {
        panic!("expected query result");
    };
    assert_eq!(rs_to.to_rows(), vec![vec![Value::Int64(50)]]);

    let SqlResult::Query(rs_to2) =
        db.execute_with_timeout("SELECT nextval('s_emb')", Some(Duration::from_secs(5)))?
    else {
        panic!("expected query result");
    };
    assert_eq!(rs_to2.to_rows(), vec![vec![Value::Int64(51)]]);
    assert_eq!(
        db.query("SELECT currval('s_emb')")?.into_raw(),
        vec![vec![Value::Int64(51)]]
    );

    Ok(())
}

#[test]
fn embedded_facade_gucs_search_path_cancel_and_resource_bounds_parity() -> rizzdb::Result<()> {
    // 1. Connection SET / SET LOCAL / RESET / SHOW / DISCARD + search_path resolution.
    let db = Database::in_memory()?;
    db.execute("CREATE SCHEMA app")?;
    db.execute("CREATE TABLE app.items (id INT PRIMARY KEY, name TEXT NOT NULL)")?;
    db.execute("INSERT INTO app.items VALUES (1, 'alpha')")?;

    let mut conn = db.connect();
    conn.execute("SET search_path = 'app'")?;
    assert_eq!(conn.search_path(), "app");
    assert_eq!(conn.show_guc("search_path")?, "app");
    let rows = conn.query("SELECT name FROM items WHERE id = 1")?;
    assert_eq!(rows.row(0).get_str("name")?, Some("alpha"));

    // SET LOCAL reverts on ROLLBACK.
    conn.begin()?;
    conn.execute("SET LOCAL search_path = 'public'")?;
    assert_eq!(conn.search_path(), "public");
    conn.rollback()?;
    assert_eq!(conn.search_path(), "app");

    // RESET & DISCARD ALL restore default search_path.
    conn.execute("RESET search_path")?;
    assert!(conn.search_path().contains("public"));
    conn.execute("SET search_path = 'app'")?;
    conn.execute("DISCARD ALL")?;
    assert!(conn.search_path().contains("public"));

    // 2. Cooperative cancel_handle aborts execution with QueryCancelled.
    let cancel = conn.cancel_handle();
    cancel.store(true, std::sync::atomic::Ordering::Release);
    let err = conn.query("SELECT 1").unwrap_err();
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
    cancel.store(false, std::sync::atomic::Ordering::Release);
    assert_eq!(conn.query("SELECT 1")?.len(), 1);

    // 3. Database::bulk_load / insert_rows honor statement_timeout, and fts_search honors
    //    query_memory_limit.
    let timed_db = Database::in_memory_with(DatabaseConfig {
        statement_timeout: Some(std::time::Duration::ZERO),
        ..Default::default()
    })?;
    let mut setup_conn = timed_db.connect();
    setup_conn.execute("SET statement_timeout = 0")?;
    setup_conn.execute("CREATE TABLE t_to (id BIGINT PRIMARY KEY)")?;
    let err = timed_db
        .bulk_load("t_to", vec![vec![rizzdb::Value::Int64(1)]])
        .unwrap_err();
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected timeout on bulk_load, got {err:?}"
    );
    let err = timed_db
        .insert_rows("t_to", vec![vec![rizzdb::Value::Int64(1)]])
        .unwrap_err();
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected timeout on insert_rows, got {err:?}"
    );

    let tight_db = Database::in_memory_with(DatabaseConfig {
        query_memory_limit: Some(64),
        ..Default::default()
    })?;
    tight_db.execute("CREATE TABLE docs (id INT PRIMARY KEY, body TEXT NOT NULL)")?;
    tight_db.execute("CREATE FULLTEXT INDEX idx_docs ON docs(body)")?;
    tight_db.execute(&format!(
        "INSERT INTO docs VALUES (1, 'needle {}')",
        "x".repeat(512)
    ))?;
    let err = tight_db.fts_search("idx_docs", "needle", 10).unwrap_err();
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on fts_search, got {err:?}"
    );

    // 4. Embedded Connection accepts REPEATABLE READ / READ ONLY / READ WRITE and rejects SERIALIZABLE.
    conn.execute("SET default_transaction_isolation = 'repeatable read'")?;
    conn.execute("SET default_transaction_read_only = on")?;
    assert_eq!(conn.show_guc("default_transaction_read_only")?, "on");
    conn.execute("SET default_transaction_read_only = off")?;
    conn.execute("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    conn.execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")?;
    conn.execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE")?;
    conn.execute("BEGIN")?;
    conn.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")?;
    assert_eq!(conn.show_guc("transaction_read_only")?, "on");
    conn.execute("ROLLBACK")?;
    for bad_sql in [
        "SET default_transaction_isolation = 'serializable'",
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    ] {
        let err = conn.execute(bad_sql).unwrap_err();
        assert!(
            matches!(err, Error::Unsupported { .. }),
            "expected Unsupported for {bad_sql}, got {err:?}"
        );
    }

    Ok(())
}

#[test]
fn bulk_load_and_embedded_session_enforce_enum_checks_and_read_only_gucs() -> rizzdb::Result<()> {
    use rizzdb::Value;

    let db = Database::in_memory()?;
    db.execute("CREATE TYPE mood AS ENUM ('sad', 'happy')")?;
    db.execute(
        "CREATE TABLE bulk_enum (id INT PRIMARY KEY, m mood NOT NULL, CHECK (m::text = 'happy'))",
    )?;
    db.execute("CREATE TABLE bulk_parent (id INT PRIMARY KEY)")?;
    db.execute("INSERT INTO bulk_parent VALUES (1)")?;
    db.execute(
        "CREATE TABLE bulk_enum_fk ( \
             id INT PRIMARY KEY, \
             pid INT NOT NULL REFERENCES bulk_parent(id), \
             m mood NOT NULL, \
             CHECK (m::text = 'happy') \
         )",
    )?;
    db.execute("CREATE SEQUENCE emb_seq START 1")?;

    let mood_def = db
        .engine_arc()
        .begin_read_only()
        .resolve_enum(
            &rizzdb_core::ParsedObjectName::unqualified("mood"),
            &["public".to_owned()],
        )
        .expect("mood enum");
    let happy = mood_def.parse_value("happy")?;
    let sad = mood_def.parse_value("sad")?;

    // 1. Direct bulk_load path enforces CHECK (m::text = 'happy') with live enum labels.
    let rep = db.bulk_load("bulk_enum", vec![vec![Value::Int32(1), happy.clone()]])?;
    assert_eq!(rep, 1);
    let err = db
        .bulk_load("bulk_enum", vec![vec![Value::Int32(2), sad.clone()]])
        .unwrap_err();
    assert!(
        matches!(err, Error::CheckViolation { .. }),
        "expected CheckViolation on direct bulk_load, got {err:?}"
    );

    // 2. FK-constrained single-txn bulk_load path also enforces CHECK (m::text = 'happy').
    let rep = db.bulk_load(
        "bulk_enum_fk",
        vec![vec![Value::Int32(10), Value::Int32(1), happy]],
    )?;
    assert_eq!(rep, 1);
    let err = db
        .bulk_load(
            "bulk_enum_fk",
            vec![vec![Value::Int32(11), Value::Int32(1), sad]],
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::CheckViolation { .. }),
        "expected CheckViolation on constrained bulk_load, got {err:?}"
    );

    // 3. Embedded Connection: RESET transaction_read_only -> Unsupported (0A000),
    //    RESET ALL inside BEGIN READ ONLY keeps transaction_read_only = on and blocks writes/nextval.
    let mut conn = db.connect();
    conn.execute("BEGIN READ ONLY")?;
    assert!(matches!(
        conn.execute("RESET transaction_read_only"),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        conn.execute("SET transaction_read_only = DEFAULT"),
        Err(Error::Unsupported { .. })
    ));
    conn.execute("RESET ALL")?;
    assert_eq!(conn.show_guc("transaction_read_only")?, "on");
    assert!(matches!(
        conn.execute("INSERT INTO bulk_parent VALUES (99)"),
        Err(Error::ReadOnlyTransaction)
    ));
    assert!(matches!(
        conn.execute("SELECT nextval('emb_seq')"),
        Err(Error::ReadOnlyTransaction)
    ));
    conn.execute("ROLLBACK")?;

    // 4. Embedded PreparedStatement WriteMemo invalidates on `SET TimeZone`.
    conn.execute("CREATE TABLE emb_tz (id INT PRIMARY KEY, ts TIMESTAMPTZ NOT NULL)")?;
    let ins = db.prepare("INSERT INTO emb_tz VALUES ($1, TIMESTAMPTZ '2026-01-01 12:00:00')")?;
    conn.execute("SET TimeZone = 'UTC'")?;
    conn.execute_prepared(&ins, &[Value::Int32(1)])?;
    conn.execute("SET TimeZone = 'Asia/Tokyo'")?;
    conn.execute_prepared(&ins, &[Value::Int32(2)])?;
    conn.execute("SET TimeZone = 'UTC'")?;
    let rows = conn
        .query("SELECT id, ts::text FROM emb_tz ORDER BY id")?
        .into_raw();
    assert_eq!(
        rows,
        vec![
            vec![Value::Int32(1), Value::text("2026-01-01 12:00:00+00")],
            vec![Value::Int32(2), Value::text("2026-01-01 03:00:00+00")],
        ]
    );

    // 5. Unentered read-only Txn on an engine with live ENUMs must still report
    //    `!has_statement()` / `!statement().is_some()` and evaluate `now()` from the wall clock
    //    rather than Unix epoch 0 (`1970-01-01`).
    let engine = db.engine_arc();
    let ro = engine.begin_read_only();
    assert!(!ro.has_statement());
    assert!(!ro.statement().is_some());
    let rs = rizzdb_query::execute_sql_query(&ro, "SELECT now()")?;
    let now_val = rs.to_rows()[0][0].clone();
    match now_val {
        Value::Timestamptz(ts) => assert!(
            ts.micros() > 1_000_000_000_000_000,
            "expected wall-clock now(), got epoch-adjacent {}",
            ts.micros()
        ),
        other => panic!("expected Timestamptz from now(), got {other:?}"),
    }
    Ok(())
}
