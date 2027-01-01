//! Durability, savepoint rollback, and `VERIFY` integration tests for `BEGIN READ ONLY`,
//! `CREATE TABLE AS`, and migration-grade `ALTER TABLE` (`docs/internals/mvcc-and-transactions.md`) across both row (`Lsm`)
//! and columnar (`Column`) storage layouts.

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SessionGucs, SqlResult, SqlSession, Statement, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig, VerifyOptions};

use super::query_rows;

fn run_for_storage(storage: &str, f: impl Fn(&str)) {
    f(storage);
}

fn with_storage(sql: &str, storage: &str) -> String {
    if storage == "column" {
        format!("{sql} WITH (storage = 'column')")
    } else {
        sql.to_owned()
    }
}

fn assert_verify_clean(engine: &Engine, label: &str) {
    let report = engine
        .verify(VerifyOptions::default())
        .unwrap_or_else(|e| panic!("{label}: verify failed: {e}"));
    assert!(
        report.findings.is_empty(),
        "{label}: unexpected verify findings: {:?}",
        report.findings
    );
}

fn exec_session(session: &mut SqlSession, sql: &str) -> rizzdb_core::Result<SqlResult> {
    let prepared = prepare_sql(sql)?;
    let (res, _) = session.execute_prepared(&prepared, &[], false, |gucs, seq_state| {
        Arc::new(
            Statement::default()
                .with_time_zone(gucs.time_zone().clone())
                .with_seq_state(Arc::clone(seq_state))
                .with_read_only(gucs.effective_transaction_read_only()),
        )
    })?;
    Ok(res)
}

#[test]
fn alter_table_ctas_wal_v12_reopen_and_verify_both_layouts() {
    for storage in ["row", "column"] {
        run_for_storage(storage, |storage| {
            let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x56A0_0001));
            {
                let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();

                execute_sql(
                    &engine,
                    &with_storage(
                        "CREATE TABLE parents (pid INT PRIMARY KEY, label TEXT)",
                        storage,
                    ),
                )
                .unwrap();
                execute_sql(&engine, "INSERT INTO parents VALUES (1, 'p1'), (2, 'p2')").unwrap();

                // CTAS with data and WITH NO DATA.
                let ctas_sql = if storage == "column" {
                    "CREATE TABLE ctas_snap (k, lbl) WITH (storage = 'column') AS SELECT pid, label FROM parents ORDER BY pid"
                } else {
                    "CREATE TABLE ctas_snap (k, lbl) AS SELECT pid, label FROM parents ORDER BY pid"
                };
                execute_sql(&engine, ctas_sql).unwrap();

                let ctas_empty_sql = if storage == "column" {
                    "CREATE TABLE ctas_empty WITH (storage = 'column') AS SELECT pid, label FROM parents WITH NO DATA"
                } else {
                    "CREATE TABLE ctas_empty AS SELECT pid, label FROM parents WITH NO DATA"
                };
                execute_sql(&engine, ctas_empty_sql).unwrap();

                // Empty table ADD COLUMN NOT NULL without default (tests dropped_defaults persistence).
                execute_sql(
                    &engine,
                    &with_storage("CREATE TABLE empty_nn (id INT PRIMARY KEY)", storage),
                )
                .unwrap();
                execute_sql(&engine, "ALTER TABLE empty_nn ADD COLUMN req TEXT NOT NULL").unwrap();

                // Migration table exercising rewrite_table + WAL v12 metadata + NOT VALID constraints.
                execute_sql(
                    &engine,
                    &with_storage(
                        "CREATE TABLE items (id INT, pid INT, score INT DEFAULT 10, name VARCHAR(20))",
                        storage,
                    ),
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "INSERT INTO items VALUES (1, 1, 50, 'alpha'), (2, 99, -5, 'beta')",
                )
                .unwrap();

                execute_sql(
                    &engine,
                    "ALTER TABLE items ADD CONSTRAINT items_pk PRIMARY KEY (id)",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items ADD CONSTRAINT items_name_uq UNIQUE (name)",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items ADD CONSTRAINT items_score_pos CHECK (score >= 0) NOT VALID",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items ADD CONSTRAINT items_pid_fk FOREIGN KEY (pid) REFERENCES parents(pid) NOT VALID",
                )
                .unwrap();
                execute_sql(&engine, "ALTER TABLE items ALTER COLUMN score DROP DEFAULT").unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items ALTER COLUMN score TYPE BIGINT USING (score * 2)",
                )
                .unwrap();
                execute_sql(&engine, "ALTER TABLE items ADD COLUMN seq_no SERIAL").unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items RENAME CONSTRAINT items_score_pos TO items_score_nonneg",
                )
                .unwrap();
                execute_sql(&engine, "ALTER TABLE items RENAME TO items_v2").unwrap();

                assert_verify_clean(&engine, &format!("{storage}/before-reopen-1"));
                engine.checkpoint_flushing().unwrap();
            }

            // Reopen #1: verify NOT VALID flags, dropped_defaults, renamed table/constraint,
            // rewritten types, and owned SERIAL sequence survive checkpoint + reopen.
            {
                let engine = Engine::open(Arc::clone(&vfs), EngineConfig::default()).unwrap();
                assert_verify_clean(&engine, &format!("{storage}/after-reopen-1"));

                assert_eq!(
                    query_rows(&engine, "SELECT k, lbl FROM ctas_snap ORDER BY k"),
                    vec![
                        vec![Value::Int32(1), Value::text("p1")],
                        vec![Value::Int32(2), Value::text("p2")],
                    ]
                );
                assert_eq!(
                    query_rows(&engine, "SELECT count(*) FROM ctas_empty"),
                    vec![vec![Value::Int64(0)]]
                );

                // Empty table NOT NULL column still rejects omitted value after reopen.
                let err = execute_sql(&engine, "INSERT INTO empty_nn (id) VALUES (1)").unwrap_err();
                assert_eq!(
                    err.sqlstate(),
                    "23502",
                    "{storage}: expected 23502, got {err:?}"
                );

                // Unvalidated constraints remain convalidated = false across reopen.
                assert_eq!(
                    query_rows(
                        &engine,
                        "SELECT conname, convalidated FROM pg_catalog.pg_constraint WHERE conname IN ('items_score_nonneg', 'items_pid_fk') ORDER BY conname"
                    ),
                    vec![
                        vec![Value::text("items_pid_fk"), Value::Bool(false)],
                        vec![Value::text("items_score_nonneg"), Value::Bool(false)],
                    ]
                );

                // Dropped default stays dropped (score inserts NULL).
                execute_sql(
                    &engine,
                    "INSERT INTO items_v2 (id, pid, name) VALUES (3, 1, 'gamma')",
                )
                .unwrap();
                assert_eq!(
                    query_rows(
                        &engine,
                        "SELECT id, score, seq_no FROM items_v2 ORDER BY id"
                    ),
                    vec![
                        vec![Value::Int32(1), Value::Int64(100), Value::Int32(1)],
                        vec![Value::Int32(2), Value::Int64(-10), Value::Int32(2)],
                        vec![Value::Int32(3), Value::Null, Value::Int32(3)],
                    ]
                );

                // VALIDATE fails while row 2 violates CHECK and FK, succeeds after fixing row 2.
                assert_eq!(
                    execute_sql(
                        &engine,
                        "ALTER TABLE items_v2 VALIDATE CONSTRAINT items_score_nonneg"
                    )
                    .unwrap_err()
                    .sqlstate(),
                    "23514"
                );
                assert_eq!(
                    execute_sql(
                        &engine,
                        "ALTER TABLE items_v2 VALIDATE CONSTRAINT items_pid_fk"
                    )
                    .unwrap_err()
                    .sqlstate(),
                    "23503"
                );

                execute_sql(
                    &engine,
                    "UPDATE items_v2 SET pid = 2, score = 20 WHERE id = 2",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items_v2 VALIDATE CONSTRAINT items_score_nonneg",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items_v2 VALIDATE CONSTRAINT items_pid_fk",
                )
                .unwrap();

                // SET NOT NULL + DROP PRIMARY KEY + reopen via WAL replay (no checkpoint).
                execute_sql(&engine, "UPDATE items_v2 SET score = 0 WHERE score IS NULL").unwrap();
                execute_sql(
                    &engine,
                    "ALTER TABLE items_v2 ALTER COLUMN score SET NOT NULL",
                )
                .unwrap();
                execute_sql(&engine, "ALTER TABLE items_v2 DROP CONSTRAINT items_pk").unwrap();
                assert_verify_clean(&engine, &format!("{storage}/before-reopen-2"));
            }

            // Reopen #2 (WAL replay without checkpoint): verify validated flags, NOT NULL, and dropped PK.
            let engine = Engine::open(Arc::clone(&vfs), EngineConfig::default()).unwrap();
            assert_verify_clean(&engine, &format!("{storage}/after-reopen-2"));
            assert_eq!(
                query_rows(
                    &engine,
                    "SELECT conname, convalidated FROM pg_catalog.pg_constraint WHERE conname IN ('items_score_nonneg', 'items_pid_fk') ORDER BY conname"
                ),
                vec![
                    vec![Value::text("items_pid_fk"), Value::Bool(true)],
                    vec![Value::text("items_score_nonneg"), Value::Bool(true)],
                ]
            );
            assert_eq!(
                execute_sql(
                    &engine,
                    "INSERT INTO items_v2 (id, pid, score, name) VALUES (4, 1, NULL, 'delta')"
                )
                .unwrap_err()
                .sqlstate(),
                "23502"
            );
            // Duplicate id is now allowed since PK was dropped, while UNIQUE(name) still holds.
            execute_sql(
                &engine,
                "INSERT INTO items_v2 (id, pid, score, name) VALUES (1, 1, 5, 'delta')",
            )
            .unwrap();
            assert_eq!(
                execute_sql(
                    &engine,
                    "INSERT INTO items_v2 (id, pid, score, name) VALUES (5, 1, 5, 'alpha')"
                )
                .unwrap_err()
                .sqlstate(),
                "23505"
            );
        });
    }
}

#[test]
fn alter_table_ctas_savepoint_rollback_and_read_only_both_layouts() {
    for storage in ["row", "column"] {
        run_for_storage(storage, |storage| {
            let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x56A0_0002));
            let engine =
                Arc::new(Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap());
            execute_sql(
                &engine,
                &with_storage("CREATE TABLE sp_t (id INT PRIMARY KEY, v INT)", storage),
            )
            .unwrap();
            execute_sql(&engine, "INSERT INTO sp_t VALUES (1, 10), (2, 20)").unwrap();

            let mut sess = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
            sess.begin_explicit().unwrap();

            sess.savepoint("sp1").unwrap();
            exec_session(
                &mut sess,
                "ALTER TABLE sp_t ALTER COLUMN v TYPE BIGINT USING (v * 10)",
            )
            .unwrap();
            exec_session(&mut sess, "ALTER TABLE sp_t RENAME TO sp_t_renamed").unwrap();
            exec_session(
                &mut sess,
                "CREATE TABLE sp_ctas AS SELECT id, v FROM sp_t_renamed",
            )
            .unwrap();
            sess.rollback_to_savepoint("sp1").unwrap();

            // After savepoint rollback: old table name, original INT values, and no sp_ctas table.
            let rows = match exec_session(&mut sess, "SELECT id, v FROM sp_t ORDER BY id").unwrap()
            {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
            assert_eq!(
                rows,
                vec![
                    vec![Value::Int32(1), Value::Int32(10)],
                    vec![Value::Int32(2), Value::Int32(20)],
                ]
            );
            assert!(exec_session(&mut sess, "SELECT * FROM sp_ctas").is_err());
            sess.commit_explicit().unwrap();

            // Read-only explicit transaction blocks DML/DDL/CTAS while allowing SELECT.
            sess.begin_explicit_with_mode(Some(true)).unwrap();
            assert_eq!(
                exec_session(&mut sess, "INSERT INTO sp_t VALUES (3, 30)")
                    .unwrap_err()
                    .sqlstate(),
                "25006"
            );
            assert_eq!(
                exec_session(&mut sess, "CREATE TABLE ro_ctas AS SELECT * FROM sp_t")
                    .unwrap_err()
                    .sqlstate(),
                "25006"
            );
            assert_eq!(
                exec_session(&mut sess, "ALTER TABLE sp_t ADD COLUMN z INT")
                    .unwrap_err()
                    .sqlstate(),
                "25006"
            );
            let ro_rows = match exec_session(&mut sess, "SELECT count(*) FROM sp_t").unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
            assert_eq!(ro_rows, vec![vec![Value::Int64(2)]]);
            sess.commit_explicit().unwrap();

            assert_verify_clean(&engine, &format!("{storage}/savepoint-ro"));
        });
    }
}
