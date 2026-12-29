//! End-to-end SQL tests for tables without a `PRIMARY KEY`:
//! DDL (row/column storage, `DEFAULT`, `CHECK`, `UNIQUE`, secondary indexes, `ALTER TABLE`),
//! DML (`INSERT`, duplicates, `UPDATE`/`DELETE` with simple, expression, and subquery `WHERE`,
//! `RETURNING`, `ON CONFLICT`, `SAVEPOINT`), `FOREIGN KEY` referencing unique/missing PK,
//! `pg_catalog`/`information_schema` reflection, and checkpoint/WAL reopen durability.

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig};

use super::{query_rows, wait_ordered_indexes_ready};

fn mem_engine() -> Engine {
    Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).expect("create engine")
}

fn run_ok(engine: &Engine, sql: &str) -> SqlResult {
    execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}"))
}

#[test]
fn keyless_sql_crud_subquery_dml_and_storage_modes() {
    for storage in ["", " WITH (storage = 'column')"] {
        let engine = mem_engine();
        run_ok(
            &engine,
            &format!(
                "CREATE TABLE logs (\
                    ts BIGINT NOT NULL, \
                    level TEXT NOT NULL DEFAULT 'info', \
                    msg TEXT, \
                    CHECK (ts >= 0)\
                ){storage}"
            ),
        );
        run_ok(
            &engine,
            "CREATE TABLE tags (id BIGINT PRIMARY KEY, lvl TEXT NOT NULL)",
        );
        run_ok(&engine, "INSERT INTO tags VALUES (1, 'warn'), (2, 'err')");

        // Duplicate rows + DEFAULT + CHECK enforcement.
        run_ok(
            &engine,
            "INSERT INTO logs (ts, msg) VALUES (10, 'a'), (10, 'a'), (20, 'b')",
        );
        run_ok(
            &engine,
            "INSERT INTO logs VALUES (30, 'warn', 'c'), (40, 'err', 'd'), (40, 'err', 'd')",
        );
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO logs VALUES (-1, 'info', 'bad')"),
            Err(Error::CheckViolation { .. })
        ));
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM logs"),
            vec![vec![Value::Int64(6)]]
        );

        // Simple UPDATE + RETURNING on duplicate rows.
        let ret = match run_ok(
            &engine,
            "UPDATE logs SET msg = 'a2' WHERE ts = 10 RETURNING ts, level, msg",
        ) {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        assert_eq!(
            ret,
            vec![
                vec![Value::Int64(10), Value::text("info"), Value::text("a2")],
                vec![Value::Int64(10), Value::text("info"), Value::text("a2")],
            ]
        );

        // Expression-filtered UPDATE (exercises expr_eval fallback `row_ids_matching_keyless`).
        run_ok(
            &engine,
            "UPDATE logs SET msg = 'upper' WHERE UPPER(level) = 'WARN' AND ts + 10 = 40",
        );
        assert_eq!(
            query_rows(&engine, "SELECT msg FROM logs WHERE ts = 30"),
            vec![vec![Value::text("upper")]]
        );

        // Subquery & correlated EXISTS DELETE (exercises subquery fallback `row_ids_matching_keyless`).
        run_ok(
            &engine,
            "DELETE FROM logs WHERE EXISTS (SELECT 1 FROM tags WHERE tags.lvl = logs.level AND tags.id = 2)",
        );
        assert_eq!(
            query_rows(&engine, "SELECT ts, level, msg FROM logs ORDER BY ts, msg"),
            vec![
                vec![Value::Int64(10), Value::text("info"), Value::text("a2")],
                vec![Value::Int64(10), Value::text("info"), Value::text("a2")],
                vec![Value::Int64(20), Value::text("info"), Value::text("b")],
                vec![Value::Int64(30), Value::text("warn"), Value::text("upper")],
            ]
        );

        // Secondary ordered + bitmap + fulltext indexes on keyless tables.
        run_ok(
            &engine,
            "CREATE INDEX idx_logs_ts ON logs USING ORDERED (ts ASC)",
        );
        run_ok(
            &engine,
            "CREATE INDEX idx_logs_lvl ON logs USING BITMAP (level)",
        );
        run_ok(
            &engine,
            "CREATE INDEX idx_logs_msg ON logs USING FULLTEXT (msg)",
        );
        wait_ordered_indexes_ready(&engine, "logs");

        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM logs WHERE ts >= 20"),
            vec![vec![Value::Int64(2)]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM logs WHERE level = 'info'"),
            vec![vec![Value::Int64(3)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT ts FROM logs WHERE fts_match('upper') ORDER BY ts"
            ),
            vec![vec![Value::Int64(30)]]
        );

        // ALTER TABLE ADD / DROP COLUMN on keyless table.
        run_ok(
            &engine,
            "ALTER TABLE logs ADD COLUMN extra BIGINT NOT NULL DEFAULT 7",
        );
        assert_eq!(
            query_rows(&engine, "SELECT SUM(extra) FROM logs"),
            vec![vec![Value::Int64(28)]]
        );
        run_ok(&engine, "ALTER TABLE logs DROP COLUMN extra");

        // SAVEPOINT / ROLLBACK TO inside a transaction on a keyless table.
        let mut txn = engine.begin();
        execute_sql_in_txn(&mut txn, "INSERT INTO logs VALUES (50, 'info', 'sp')")
            .expect("insert in txn");
        let sp = txn.savepoint();
        execute_sql_in_txn(&mut txn, "DELETE FROM logs WHERE ts = 50").expect("delete in txn");
        txn.rollback_to(sp);
        txn.commit().expect("commit");
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM logs WHERE ts = 50"),
            vec![vec![Value::Int64(1)]]
        );
    }
}

#[test]
fn keyless_sql_unique_on_conflict_fk_and_pg_catalog() {
    let engine = mem_engine();

    // Keyless parent with UNIQUE column and a completely unconstrained keyless table.
    run_ok(
        &engine,
        "CREATE TABLE users_no_pk (code TEXT NOT NULL UNIQUE, name TEXT NOT NULL)",
    );
    run_ok(
        &engine,
        "CREATE TABLE raw_events (kind TEXT NOT NULL, val BIGINT)",
    );

    // ON CONFLICT against UNIQUE index on keyless table.
    run_ok(
        &engine,
        "INSERT INTO users_no_pk VALUES ('u1', 'Alice'), ('u2', 'Bob')",
    );
    run_ok(
        &engine,
        "INSERT INTO users_no_pk VALUES ('u1', 'Alice2') ON CONFLICT (code) DO UPDATE SET name = EXCLUDED.name",
    );
    run_ok(
        &engine,
        "INSERT INTO users_no_pk VALUES ('u2', 'Bob2') ON CONFLICT DO NOTHING",
    );
    assert_eq!(
        query_rows(&engine, "SELECT code, name FROM users_no_pk ORDER BY code"),
        vec![
            vec![Value::text("u1"), Value::text("Alice2")],
            vec![Value::text("u2"), Value::text("Bob")],
        ]
    );

    // ON CONFLICT DO NOTHING on keyless table with no unique constraints inserts duplicates.
    run_ok(
        &engine,
        "INSERT INTO raw_events VALUES ('a', 1), ('a', 1) ON CONFLICT DO NOTHING",
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM raw_events"),
        vec![vec![Value::Int64(2)]]
    );

    // FOREIGN KEY without referenced column list fails when parent has no PK.
    assert!(matches!(
        execute_sql(
            &engine,
            "CREATE TABLE bad_child (u TEXT REFERENCES users_no_pk)"
        ),
        Err(Error::InvalidQuery { ref message, .. }) if message.contains("no primary key")
    ));

    // FOREIGN KEY referencing a UNIQUE column on a keyless parent works with CASCADE.
    run_ok(
        &engine,
        "CREATE TABLE sessions (tok TEXT NOT NULL, user_code TEXT REFERENCES users_no_pk(code) ON DELETE CASCADE)",
    );
    run_ok(
        &engine,
        "INSERT INTO sessions VALUES ('s1', 'u1'), ('s2', 'u2')",
    );
    assert!(matches!(
        execute_sql(&engine, "INSERT INTO sessions VALUES ('s3', 'missing')"),
        Err(Error::ForeignKeyViolation { .. })
    ));

    // pg_catalog & information_schema: no synthetic `_pkey` entries for keyless tables,
    // and FK `conindid` / `unique_constraint_name` resolve to the parent's UNIQUE index.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT relname FROM pg_catalog.pg_class WHERE relname LIKE '%_pkey'"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT conname FROM pg_catalog.pg_constraint WHERE contype = 'p'"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT indexname FROM pg_catalog.pg_indexes WHERE indexname LIKE '%_pkey'"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT constraint_name FROM information_schema.table_constraints WHERE constraint_type = 'PRIMARY KEY'"
        ),
        Vec::<Vec<Value>>::new()
    );
    let fk_indid = query_rows(
        &engine,
        "SELECT c.conindid, i.oid FROM pg_catalog.pg_constraint c \
         JOIN pg_catalog.pg_class i ON i.oid = c.conindid \
         WHERE c.contype = 'f'",
    );
    assert_eq!(fk_indid.len(), 1);
    assert_eq!(fk_indid[0][0], fk_indid[0][1]);
    let ref_con = query_rows(
        &engine,
        "SELECT unique_constraint_name FROM information_schema.referential_constraints",
    );
    assert_eq!(ref_con.len(), 1);
    assert!(
        !matches!(&ref_con[0][0], Value::Text(s) if s.ends_with("_pkey")),
        "expected unique index constraint name, got {:?}",
        ref_con[0][0]
    );

    // CASCADE delete on keyless parent cascades to keyless child.
    run_ok(&engine, "DELETE FROM users_no_pk WHERE code = 'u1'");
    assert_eq!(
        query_rows(&engine, "SELECT tok, user_code FROM sessions ORDER BY tok"),
        vec![vec![Value::text("s2"), Value::text("u2")]]
    );
}

#[test]
fn keyless_sql_persists_across_checkpoint_and_reopen() {
    let vfs = Arc::new(SimVfs::new(77));
    let cfg = || EngineConfig {
        lsm: LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::clone(&vfs) as _, cfg()).expect("create engine");
    run_ok(
        &engine,
        "CREATE TABLE metrics (ts BIGINT NOT NULL, host TEXT NOT NULL, val BIGINT) WITH (storage = 'column')",
    );
    run_ok(
        &engine,
        "INSERT INTO metrics VALUES (1, 'a', 10), (1, 'a', 10), (2, 'b', 20)",
    );
    engine.checkpoint().expect("checkpoint");
    run_ok(&engine, "INSERT INTO metrics VALUES (3, 'c', 30)");
    run_ok(&engine, "UPDATE metrics SET val = 99 WHERE host = 'b'");
    drop(engine);

    let reopened = Engine::open(vfs, cfg()).expect("reopen engine");
    assert_eq!(
        query_rows(
            &reopened,
            "SELECT ts, host, val FROM metrics ORDER BY ts, host, val"
        ),
        vec![
            vec![Value::Int64(1), Value::text("a"), Value::Int64(10)],
            vec![Value::Int64(1), Value::text("a"), Value::Int64(10)],
            vec![Value::Int64(2), Value::text("b"), Value::Int64(99)],
            vec![Value::Int64(3), Value::text("c"), Value::Int64(30)],
        ]
    );
}
