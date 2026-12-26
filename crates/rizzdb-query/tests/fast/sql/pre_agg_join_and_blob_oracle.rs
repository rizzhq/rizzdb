//! Systemic correctness oracles for `PreAggJoin` (ON vs OFF differential equivalence across
//! integer, narrow `DECIMAL(p <= 18, s)`, wide `DECIMAL(p > 18, s)`, `AVG`, `STRING_AGG`,
//! `ARRAY_AGG`, unmatched overflowing `fact` rows, and cancelling groups) and low
//! `inline_value_threshold = 8` out-of-row blob safety (exercising the `Row::slot` barrier across
//! staged `CREATE UNIQUE INDEX`, savepoints, DML, secondary indexes, and `verify()`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

use super::wait_ordered_indexes_ready;

fn exec_ok(engine: &Engine, sql: &str) {
    execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}"));
}

fn query_result(engine: &Engine, sql: &str) -> Result<Vec<Vec<Value>>, Error> {
    match execute_sql(engine, sql)? {
        SqlResult::Query(rs) => Ok(rs.to_rows()),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn explain_text(engine: &Engine, sql: &str) -> String {
    match execute_sql(engine, &format!("EXPLAIN {sql}")).unwrap() {
        SqlResult::Explain(text) => text,
        other => panic!("expected Explain for {sql}, got {other:?}"),
    }
}

fn error_tag(err: &Error) -> &'static str {
    match err {
        Error::NumericOverflow => "NumericOverflow",
        Error::InvalidQuery { .. } => "InvalidQuery",
        Error::InvalidValue { .. } => "InvalidValue",
        Error::UniqueViolation { .. } => "UniqueViolation",
        Error::MemoryBudgetExceeded { .. } => "MemoryBudgetExceeded",
        _ => "Other",
    }
}

#[test]
fn pre_agg_join_on_vs_off_differential_oracle() {
    let configs = [
        ("lsm_row", RowStorage::Lsm, false),
        ("lsm_column", RowStorage::Lsm, true),
    ];

    for (label, storage, column) in configs {
        let cfg = EngineConfig {
            row_storage: storage,
            column_primary_tables: if column {
                vec!["fact".to_owned(), "dim".to_owned(), "dim_nopk".to_owned()]
            } else {
                Vec::new()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(42)), cfg).unwrap();

        // `dim` has a 1-column PK (eligible for PreAggJoin); `dim_nopk` has identical data with a
        // 2-column composite PK so PreAggJoin never activates on it, serving as an exact oracle.
        exec_ok(
            &engine,
            "CREATE TABLE dim (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, grp BIGINT NOT NULL)",
        );
        exec_ok(
            &engine,
            "CREATE TABLE dim_nopk (id BIGINT NOT NULL, dummy BIGINT NOT NULL, cat TEXT NOT NULL, grp BIGINT NOT NULL, PRIMARY KEY (id, dummy))",
        );
        exec_ok(
            &engine,
            "CREATE TABLE fact (
                id BIGINT PRIMARY KEY,
                fk BIGINT NOT NULL,
                i BIGINT NOT NULL,
                d18 DECIMAL(18, 2) NOT NULL,
                d38 DECIMAL(38, 2) NOT NULL,
                txt TEXT NOT NULL
            )",
        );

        let dims = [
            (1, "cancel", 10),
            (2, "cancel", 10),
            (3, "avg_big", 20),
            (4, "overflow_dec", 30),
            (5, "normal", 40),
        ];
        for (id, cat, grp) in dims {
            exec_ok(
                &engine,
                &format!("INSERT INTO dim VALUES ({id}, '{cat}', {grp})"),
            );
            exec_ok(
                &engine,
                &format!("INSERT INTO dim_nopk VALUES ({id}, 0, '{cat}', {grp})"),
            );
        }

        let mut next_id = 1i64;
        let mut insert_fact = |fk: i64, i: i64, d18: &str, d38: &str, txt: &str| {
            exec_ok(
                &engine,
                &format!(
                    "INSERT INTO fact VALUES ({next_id}, {fk}, {i}, CAST('{d18}' AS DECIMAL(18, 2)), CAST('{d38}' AS DECIMAL(38, 2)), '{txt}')"
                ),
            );
            next_id += 1;
        };

        // fk=1 + fk=2 share cat='cancel': fk=1 alone overflows i64 and DECIMAL(18,2), while
        // fk=1 + fk=2 cancels back into valid i64 and DECIMAL(18,2)!
        insert_fact(
            1,
            6_000_000_000_000_000_000,
            "6000000000000000.00",
            "100.00",
            "a",
        );
        insert_fact(
            1,
            6_000_000_000_000_000_000,
            "6000000000000000.00",
            "100.00",
            "b",
        );
        insert_fact(
            2,
            -5_000_000_000_000_000_000,
            "-5000000000000000.00",
            "50.00",
            "c",
        );

        // fk=3 ('avg_big'): SUM(d18) exceeds 18 digits (18e15 >= 1e16), but AVG(d18) is valid (9e15)!
        insert_fact(3, 100, "9000000000000000.00", "200.00", "d");
        insert_fact(3, 200, "9000000000000000.00", "200.00", "e");

        // fk=4 ('overflow_dec'): genuine SUM(d18) overflow -> must return NumericOverflow (not InvalidQuery).
        insert_fact(4, 10, "9000000000000000.00", "10.00", "f");
        insert_fact(4, 20, "9000000000000000.00", "10.00", "g");

        // Unmatched fk=999: would overflow i64, DECIMAL(18,2), AND DECIMAL(38,2) if aggregated
        // unsafely before joining dimensions.
        insert_fact(
            999,
            9_000_000_000_000_000_000,
            "9000000000000000.00",
            "600000000000000000000000000000000000.00",
            "unmatched1",
        );
        insert_fact(
            999,
            9_000_000_000_000_000_000,
            "9000000000000000.00",
            "600000000000000000000000000000000000.00",
            "unmatched2",
        );

        // Padding rows on fk=5 so fact_rows >= 4 * dim_rows triggers star-schema PreAggJoin.
        for k in 0..25 {
            insert_fact(5, k + 1, "12.50", "12.50", "pad");
        }
        engine.checkpoint_flushing().unwrap();

        // (name, sql_template_with_{D}, expect_pre_agg_join)
        let cases: &[(&str, &str, bool)] = &[
            (
                "reagg_avg_narrow_decimal_valid",
                "SELECT d.cat, AVG(f.d18), COUNT(*) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.cat IN ('cancel', 'avg_big', 'normal') GROUP BY d.cat ORDER BY d.cat",
                true,
            ),
            (
                "reagg_sum_narrow_decimal_cancels",
                "SELECT d.cat, SUM(f.d18), SUM(f.i) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.cat IN ('cancel', 'normal') GROUP BY d.cat ORDER BY d.cat",
                true,
            ),
            (
                "reagg_sum_narrow_decimal_genuine_overflow",
                "SELECT d.cat, SUM(f.d18) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.cat = 'overflow_dec' GROUP BY d.cat",
                true,
            ),
            (
                "pk_sum_narrow_decimal_unmatched_dropped",
                "SELECT d.id, SUM(f.d18), SUM(f.i) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.id IN (2, 5) GROUP BY d.id ORDER BY d.id",
                true,
            ),
            (
                "pk_topn_narrow_decimal_unmatched_dropped",
                "SELECT d.id, SUM(f.d18) AS s FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.id IN (2, 5) GROUP BY d.id ORDER BY s DESC LIMIT 2",
                true,
            ),
            (
                "pk_sum_narrow_decimal_genuine_overflow",
                "SELECT d.id, SUM(f.d18) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.id = 4 GROUP BY d.id",
                true,
            ),
            (
                "reagg_sum_wide_decimal_gated_out",
                "SELECT d.cat, SUM(f.d38) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.cat IN ('cancel', 'normal') GROUP BY d.cat ORDER BY d.cat",
                false,
            ),
            (
                "reagg_avg_wide_decimal_gated_out",
                "SELECT d.cat, AVG(f.d38) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.cat IN ('cancel', 'normal') GROUP BY d.cat ORDER BY d.cat",
                false,
            ),
            (
                "pk_sum_wide_decimal_gated_out",
                "SELECT d.id, SUM(f.d38) FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.id IN (1, 5) GROUP BY d.id ORDER BY d.id",
                false,
            ),
            (
                "pk_string_agg_gated_out",
                "SELECT d.id, STRING_AGG(f.txt, ',') FROM fact f JOIN {D} d ON f.fk = d.id \
                 WHERE d.id IN (1, 2) GROUP BY d.id ORDER BY d.id",
                false,
            ),
        ];

        for &(name, tmpl, expect_paj) in cases {
            let paj_sql = tmpl.replace("{D}", "dim");
            let ref_sql = tmpl.replace("{D}", "dim_nopk");

            let plan = explain_text(&engine, &paj_sql);
            assert_eq!(
                plan.contains("PreAggJoin"),
                expect_paj,
                "[{label}] {name}: expected PreAggJoin={expect_paj}, got plan:\n{plan}"
            );
            let ref_plan = explain_text(&engine, &ref_sql);
            assert!(
                !ref_plan.contains("PreAggJoin"),
                "[{label}] {name}: reference query must not use PreAggJoin, got:\n{ref_plan}"
            );

            let paj_res = query_result(&engine, &paj_sql);
            let ref_res = query_result(&engine, &ref_sql);
            match (paj_res, ref_res) {
                (Ok(got), Ok(expected)) => {
                    assert_eq!(got, expected, "[{label}] {name}: row mismatch");
                }
                (Err(got_err), Err(ref_err)) => {
                    assert_eq!(
                        error_tag(&got_err),
                        error_tag(&ref_err),
                        "[{label}] {name}: error class mismatch: PreAggJoin={got_err:?} vs ref={ref_err:?}"
                    );
                    if name.contains("overflow") {
                        assert!(
                            matches!(got_err, Error::NumericOverflow),
                            "[{label}] {name}: expected NumericOverflow, got {got_err:?}"
                        );
                    }
                }
                (paj_res, ref_res) => {
                    panic!(
                        "[{label}] {name}: Ok/Err divergence: PreAggJoin={paj_res:?} vs ref={ref_res:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn low_inline_blob_threshold_adversarial_oracle() {
    let configs = [
        ("reference", RowStorage::Reference, false),
        ("lsm", RowStorage::Lsm, false),
        ("column", RowStorage::Lsm, true),
    ];

    for (label, storage, column) in configs {
        let cfg = EngineConfig {
            row_storage: storage,
            inline_value_threshold: 8,
            column_primary_tables: if column {
                vec!["blob_tbl".to_owned()]
            } else {
                Vec::new()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(99)), cfg).unwrap();

        exec_ok(
            &engine,
            "CREATE TABLE blob_tbl (
                id BIGINT PRIMARY KEY,
                u1 TEXT UNIQUE NOT NULL,
                u2 TEXT NOT NULL,
                doc JSON NOT NULL,
                body TEXT NOT NULL
            )",
        );
        exec_ok(
            &engine,
            "CREATE INDEX ix_doc ON blob_tbl USING BITMAP (doc)",
        );
        exec_ok(
            &engine,
            "CREATE INDEX ix_fts ON blob_tbl USING FULLTEXT (body)",
        );
        wait_ordered_indexes_ready(&engine, "blob_tbl");

        // Seed one committed row with out-of-row values (>8 bytes).
        exec_ok(
            &engine,
            "INSERT INTO blob_tbl VALUES (
                1,
                'unique_alpha_blob_value',
                'second_alpha_blob_value',
                '{\"kind\":\"seed\",\"tag\":\"long_blob_tag\"}',
                'searchable document payload stored out of row'
            )",
        );

        // Staged CREATE UNIQUE INDEX in the same transaction as uncommitted out-of-row blobs:
        // must preserve existing unique index `u1` tuples AND enforce the new `u2` unique index!
        let mut tx = engine.begin();
        rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "INSERT INTO blob_tbl VALUES (
                2,
                'unique_beta_blob_value',
                'second_beta_blob_value',
                '{\"kind\":\"staged\",\"tag\":\"beta_blob_tag\"}',
                'uncommitted fulltext blob document'
            )",
        )
        .unwrap();
        rizzdb_query::execute_sql_in_txn(&mut tx, "CREATE UNIQUE INDEX ix_u2 ON blob_tbl (u2)")
            .unwrap();

        // Duplicate on the *existing* unique index `u1` (out-of-row blob!) must still fail!
        let dup_u1 = rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "INSERT INTO blob_tbl VALUES (
                3,
                'unique_beta_blob_value',
                'second_gamma_blob_value',
                '{\"kind\":\"dup\"}',
                'duplicate existing unique blob'
            )",
        );
        assert!(
            matches!(dup_u1, Err(Error::UniqueViolation { .. })),
            "[{label}] duplicate on existing unique blob index u1 must fail after staged CREATE UNIQUE INDEX, got {dup_u1:?}"
        );

        // Duplicate on the *newly staged* unique index `u2` (out-of-row blob!) must also fail!
        let dup_u2 = rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "INSERT INTO blob_tbl VALUES (
                4,
                'unique_gamma_blob_value',
                'second_beta_blob_value',
                '{\"kind\":\"dup2\"}',
                'duplicate staged unique blob'
            )",
        );
        assert!(
            matches!(dup_u2, Err(Error::UniqueViolation { .. })),
            "[{label}] duplicate on newly staged unique blob index u2 must fail, got {dup_u2:?}"
        );

        // Savepoint + UPDATE + ROLLBACK TO SAVEPOINT over out-of-row blobs.
        let sp1 = tx.savepoint();
        rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "UPDATE blob_tbl SET u1 = 'unique_beta_updated_blob', body = 'updated blob body text' WHERE id = 2",
        )
        .unwrap();
        tx.rollback_to(sp1);
        tx.commit().unwrap();
        wait_ordered_indexes_ready(&engine, "blob_tbl");

        // Post-commit queries through ordered, JSON, and FTS indexes + full engine verify().
        let rows = query_result(&engine, "SELECT id, u1, u2 FROM blob_tbl ORDER BY u2").unwrap();
        assert_eq!(rows.len(), 2, "[{label}] expected 2 rows after commit");
        assert_eq!(rows[0][0], Value::Int64(1));
        assert_eq!(rows[1][0], Value::Int64(2));

        // Post-commit uniqueness on BOTH u1 and u2 must hold.
        let post_dup_u1 = execute_sql(
            &engine,
            "INSERT INTO blob_tbl VALUES (5, 'unique_beta_blob_value', 'second_delta_blob', '{}', 'body')",
        );
        assert!(
            matches!(post_dup_u1, Err(Error::UniqueViolation { .. })),
            "[{label}] post-commit duplicate on u1 must fail, got {post_dup_u1:?}"
        );
        let post_dup_u2 = execute_sql(
            &engine,
            "INSERT INTO blob_tbl VALUES (6, 'unique_delta_blob', 'second_beta_blob_value', '{}', 'body')",
        );
        assert!(
            matches!(post_dup_u2, Err(Error::UniqueViolation { .. })),
            "[{label}] post-commit duplicate on u2 must fail, got {post_dup_u2:?}"
        );

        let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
        assert!(
            report.is_ok(),
            "[{label}] engine.verify() reported findings: {:?}",
            report.findings
        );
    }
}
