//! Durability, savepoint rollback, and `VERIFY` integration tests for `BEGIN READ ONLY`,
//! `CREATE TABLE AS`, and migration-grade `ALTER TABLE` (`docs/internals/mvcc-and-transactions.md`) across both row (`Lsm`)
//! and columnar (`Column`) storage layouts.

use std::sync::Arc;

use rizzdb_core::{Error, MemoryClass, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{
    SessionGucs, SqlResult, SqlSession, Statement, execute_sql, execute_sql_with, prepare_sql,
};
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

fn assert_no_spill_leaks(engine: &Engine, sim: &SimVfs, label: &str) {
    let leftover: Vec<String> = sim
        .list()
        .expect("list vfs files")
        .into_iter()
        .filter(|name| name.starts_with("txn-spill-"))
        .collect();
    assert!(
        leftover.is_empty(),
        "{label}: leaked txn-spill temp files: {leftover:?}"
    );
    assert_eq!(
        engine.memory_manager().used(MemoryClass::TxnSpill),
        0,
        "{label}: leaked TxnSpill bytes"
    );
}

#[test]
fn alter_table_streaming_spill_and_cancel_both_layouts() {
    for storage in ["row", "column"] {
        run_for_storage(storage, |storage| {
            let sim = Arc::new(SimVfs::new(0x56A0_0099));
            let vfs: Arc<dyn Vfs> = Arc::clone(&sim) as Arc<dyn Vfs>;
            let cfg = EngineConfig {
                write_set_spill_bytes: 64 * 1024,
                ..Default::default()
            };
            let engine = Engine::create(vfs, cfg).unwrap();

            execute_sql(
                &engine,
                &with_storage("CREATE TABLE parents (pkey TEXT PRIMARY KEY)", storage),
            )
            .unwrap();
            let pkey_base = "p".repeat(120);
            for p in 0..8 {
                execute_sql(
                    &engine,
                    &format!("INSERT INTO parents VALUES ('{pkey_base}-{p:02}')"),
                )
                .unwrap();
            }

            execute_sql(
                &engine,
                &with_storage(
                    "CREATE TABLE big (id INT, pkey TEXT, payload TEXT, tag INT)",
                    storage,
                ),
            )
            .unwrap();
            execute_sql(&engine, "CREATE INDEX big_tag_idx ON big (tag)").unwrap();

            // 1,200 rows x ~260 bytes ≈ 310 KiB > 64 KiB RowSpillBuffer threshold.
            let pad = "x".repeat(120);
            let mut tx = engine.begin();
            for batch in 0..12 {
                let mut sql = String::from("INSERT INTO big VALUES ");
                for j in 0..100 {
                    let i = batch * 100 + j + 1;
                    if j > 0 {
                        sql.push_str(", ");
                    }
                    let p = i % 8;
                    sql.push_str(&format!("({i}, '{pkey_base}-{p:02}', '{pad}-{i:04}', {i})"));
                }
                rizzdb_query::execute_sql_in_txn(&mut tx, &sql).unwrap();
            }
            tx.commit().unwrap();
            assert_no_spill_leaks(&engine, &sim, &format!("{storage}/after-seed"));

            // 1. Metadata-only ADD COLUMN (nullable, no default) must NOT spill or materialize.
            let spill_before = sim.appended_bytes("txn-spill-");
            execute_sql(&engine, "ALTER TABLE big ADD COLUMN note TEXT").unwrap();
            assert_eq!(
                sim.appended_bytes("txn-spill-"),
                spill_before,
                "{storage}: nullable default-less ADD COLUMN must stay metadata-only"
            );
            // NOT NULL without default fails fast in O(1) with 23502 and zero spill.
            let nn_err = execute_sql(&engine, "ALTER TABLE big ADD COLUMN req TEXT NOT NULL")
                .expect_err("NOT NULL without default on non-empty table must fail");
            assert_eq!(nn_err.sqlstate(), "23502");
            assert_eq!(sim.appended_bytes("txn-spill-"), spill_before);
            assert_no_spill_leaks(&engine, &sim, &format!("{storage}/metadata-add-col"));

            // 2. Backfilled ADD COLUMN with DEFAULT streams through RowSpillBuffer (spills to VFS).
            let spill_before = sim.appended_bytes("txn-spill-");
            execute_sql(&engine, "ALTER TABLE big ADD COLUMN extra INT DEFAULT 7").unwrap();
            assert!(
                sim.appended_bytes("txn-spill-") > spill_before,
                "{storage}: backfilled ADD COLUMN must spill through RowSpillBuffer"
            );
            assert_no_spill_leaks(&engine, &sim, &format!("{storage}/add-col-default"));

            // 3. SET NOT NULL, ADD PRIMARY KEY, ALTER COLUMN TYPE, and DROP PRIMARY KEY all spill.
            for (label, sql) in [
                (
                    "set-not-null",
                    "ALTER TABLE big ALTER COLUMN tag SET NOT NULL",
                ),
                (
                    "add-pk",
                    "ALTER TABLE big ADD CONSTRAINT big_pk PRIMARY KEY (id)",
                ),
                (
                    "alter-type",
                    "ALTER TABLE big ALTER COLUMN tag TYPE BIGINT USING (tag * 2)",
                ),
                ("drop-pk", "ALTER TABLE big DROP CONSTRAINT big_pk"),
            ] {
                let before = sim.appended_bytes("txn-spill-");
                execute_sql(&engine, sql).unwrap();
                assert!(
                    sim.appended_bytes("txn-spill-") > before,
                    "{storage}/{label}: expected RowSpillBuffer spill"
                );
                assert_no_spill_leaks(&engine, &sim, &format!("{storage}/{label}"));
            }

            // 4. Streaming FK validation spills projected FK tuples (> 64 KiB for 1,200 x 123B keys).
            let before = sim.appended_bytes("txn-spill-");
            execute_sql(
                &engine,
                "ALTER TABLE big ADD CONSTRAINT big_fk FOREIGN KEY (pkey) REFERENCES parents (pkey)",
            )
            .unwrap();
            assert!(
                sim.appended_bytes("txn-spill-") > before,
                "{storage}/add-fk: expected FK tuple RowSpillBuffer spill"
            );
            assert_no_spill_leaks(&engine, &sim, &format!("{storage}/add-fk"));

            execute_sql(
                &engine,
                "ALTER TABLE big ADD CONSTRAINT big_fk2 FOREIGN KEY (pkey) REFERENCES parents (pkey) NOT VALID",
            )
            .unwrap();
            let before = sim.appended_bytes("txn-spill-");
            execute_sql(&engine, "ALTER TABLE big VALIDATE CONSTRAINT big_fk2").unwrap();
            assert!(
                sim.appended_bytes("txn-spill-") > before,
                "{storage}/validate-fk: expected FK tuple RowSpillBuffer spill"
            );
            assert_no_spill_leaks(&engine, &sim, &format!("{storage}/validate-fk"));

            let expected_sum: i64 = (1..=1200_i64).map(|i| i * 2).sum();
            assert_eq!(
                query_rows(&engine, "SELECT count(*), sum(tag), sum(extra) FROM big"),
                vec![vec![
                    Value::Int64(1200),
                    Value::Int64(expected_sum),
                    Value::Int64(1200 * 7),
                ]]
            );

            // 5. Cooperative cancellation in scan stage (k=200) and re-insert stage (k=1600) of
            // spilled table rewrite leaves the table untouched with zero temp file or memory leaks.
            for (stage, cancel_k) in [("scan-stage", 200_u64), ("reinsert-stage", 1600_u64)] {
                let st = Arc::new(Statement::new().with_cancel_on_index(cancel_k));
                let err = execute_sql_with(
                    &engine,
                    "ALTER TABLE big ALTER COLUMN tag TYPE BIGINT USING (tag + 1)",
                    &st,
                )
                .expect_err("cancelled rewrite must fail with QueryCancelled");
                assert!(
                    matches!(err, Error::QueryCancelled { .. }),
                    "{storage}/{stage}: expected QueryCancelled, got {err:?}"
                );
                assert_no_spill_leaks(&engine, &sim, &format!("{storage}/cancel-{stage}"));
                assert_eq!(
                    query_rows(&engine, "SELECT count(*), sum(tag) FROM big"),
                    vec![vec![Value::Int64(1200), Value::Int64(expected_sum)]]
                );
            }

            // 6. Cooperative cancellation during streaming FK validation (scan & verify phases).
            for (phase, cancel_k) in [("fk-scan", 200_u64), ("fk-verify", 1600_u64)] {
                let st = Arc::new(Statement::new().with_cancel_on_index(cancel_k));
                let err = execute_sql_with(
                    &engine,
                    "ALTER TABLE big ADD CONSTRAINT big_fk_cancel FOREIGN KEY (pkey) REFERENCES parents (pkey)",
                    &st,
                )
                .expect_err("cancelled FK validation must fail with QueryCancelled");
                assert!(
                    matches!(err, Error::QueryCancelled { .. }),
                    "{storage}/{phase}: expected QueryCancelled, got {err:?}"
                );
                assert_no_spill_leaks(&engine, &sim, &format!("{storage}/cancel-{phase}"));
            }

            assert_verify_clean(&engine, &format!("{storage}/streaming-alter"));
        });
    }
}
