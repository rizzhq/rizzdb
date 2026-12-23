//! Fast deterministic smoke suite (`< 1 s` in `[profile.ci]`) for the seed-driven SQL differential
//! oracle, adversarial never-panics / budget checker, and regressions uncovered by the oracle.

#![allow(clippy::unwrap_used)]

#[path = "../sql_oracle_harness/mod.rs"]
mod sql_oracle_harness;

use std::sync::Arc;

use rizzdb_core::{DataType, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{ResultSet, SqlResult, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

fn query_rs(engine: &Engine, sql: &str) -> ResultSet {
    match execute_sql(engine, sql).unwrap() {
        SqlResult::Query(rs) => rs,
        other => panic!("expected SqlResult::Query for `{sql}`, got {other:?}"),
    }
}

#[test]
fn randomized_sql_differential_smoke() {
    let mut sqlite = sql_oracle_harness::SqliteOracle::spawn();
    let seed = rizzdb_seed::env_seed().unwrap_or(0xA1D5_0001);
    rizzdb_seed::for_seeds([seed], |s| {
        sql_oracle_harness::run_differential_seed(s, 7, &mut sqlite);
    });
}

#[test]
fn adversarial_sql_never_panics_and_respects_budgets_smoke() {
    let seed = rizzdb_seed::env_seed().unwrap_or(0xA1D5_0002);
    rizzdb_seed::for_seeds([seed], |s| {
        sql_oracle_harness::run_adversarial_never_panics_seed(s, 100);
    });
}

#[test]
fn mixed_scale_decimal_and_limit_zero_type_regressions() {
    let engine =
        Engine::create(Arc::new(SimVfs::new(0xDEC1_0001)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE dec_t (\
            id BIGINT PRIMARY KEY, \
            grp TEXT NOT NULL, \
            p2 DECIMAL(10, 2), \
            t4 DECIMAL(14, 4)\
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO dec_t VALUES \
         (1, 'a', DECIMAL '50.25', DECIMAL '50.2500'), \
         (2, 'a', DECIMAL '50.25', DECIMAL '50.2501'), \
         (3, 'b', DECIMAL '12.50', NULL), \
         (4, 'b', NULL, DECIMAL '0.1250')",
    )
    .unwrap();

    // 1. Mixed-scale Decimal comparisons across plain scan, IN (SELECT ...), JOIN ON, and expr_eval.
    let eq_lit = query_rs(
        &engine,
        "SELECT id FROM dec_t WHERE p2 = DECIMAL '50.2500' ORDER BY id",
    );
    assert_eq!(
        eq_lit.to_rows(),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );

    let non_lossless_eq = query_rs(
        &engine,
        "SELECT id FROM dec_t WHERE p2 = DECIMAL '50.2501' ORDER BY id",
    );
    assert!(non_lossless_eq.to_rows().is_empty());

    let non_lossless_lt = query_rs(
        &engine,
        "SELECT id FROM dec_t WHERE p2 < DECIMAL '50.2501' ORDER BY id",
    );
    assert_eq!(
        non_lossless_lt.to_rows(),
        vec![
            vec![Value::Int64(1)],
            vec![Value::Int64(2)],
            vec![Value::Int64(3)],
        ]
    );

    let col_vs_col = query_rs(&engine, "SELECT id FROM dec_t WHERE p2 = t4 ORDER BY id");
    assert_eq!(col_vs_col.to_rows(), vec![vec![Value::Int64(1)]]);

    let in_subq = query_rs(
        &engine,
        "SELECT id FROM dec_t WHERE p2 IN (SELECT t4 FROM dec_t WHERE t4 IS NOT NULL) ORDER BY id",
    );
    assert_eq!(
        in_subq.to_rows(),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );

    let join_mixed = query_rs(
        &engine,
        "SELECT a.id, b.id FROM dec_t a INNER JOIN dec_t b ON a.p2 = b.t4 ORDER BY a.id, b.id",
    );
    assert_eq!(
        join_mixed.to_rows(),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(1)],
        ]
    );

    // 2. Column/wire DataType agreement across PreparedSql::describe, LIMIT 0, WHERE false, and
    //    single-branch vs multi-branch non-empty execution (ADR-0026).
    let proj_sql = "SELECT \
        p2, \
        CASE WHEN id <= 2 THEN p2 ELSE t4 END AS chosen_dec, \
        COALESCE(t4, p2) AS coal_dec, \
        NULLIF(p2, DECIMAL '50.2500') AS nif_dec \
        FROM dec_t";
    let expected_cols = vec![
        ("p2".to_owned(), DataType::decimal(10, 2).unwrap()),
        ("chosen_dec".to_owned(), DataType::decimal(18, 4).unwrap()),
        ("coal_dec".to_owned(), DataType::decimal(18, 4).unwrap()),
        ("nif_dec".to_owned(), DataType::decimal(10, 2).unwrap()),
    ];

    let prepared = prepare_sql(proj_sql).unwrap();
    let tx = engine.begin();
    let described = prepared.describe(&tx).unwrap().columns.unwrap();
    drop(tx);
    assert_eq!(described, expected_cols);

    for suffix in [
        " ORDER BY id",
        " WHERE id = 1",
        " WHERE id = 4",
        " WHERE false",
        " ORDER BY id LIMIT 0",
    ] {
        let rs = query_rs(&engine, &format!("{proj_sql}{suffix}"));
        assert_eq!(rs.columns(), expected_cols.as_slice(), "suffix={suffix}");
    }

    // 3. Aggregate expression projections preserve inferred Decimal output types on empty & LIMIT 0.
    let agg_sql = "SELECT grp, SUM(COALESCE(p2, DECIMAL '0.00')) AS s FROM dec_t GROUP BY grp";
    let full_agg = query_rs(&engine, agg_sql);
    let empty_agg = query_rs(&engine, &format!("{agg_sql} LIMIT 0"));
    assert_eq!(empty_agg.columns(), full_agg.columns());
    assert_eq!(full_agg.columns()[1].1, DataType::decimal(18, 2).unwrap());
}

fn split_sql_script(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            cur.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push(chars.next().unwrap());
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            chars.next();
            for nc in chars.by_ref() {
                if nc == '\n' {
                    cur.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '\'' {
            in_single = true;
            cur.push(c);
        } else if c == ';' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    out
}

/// Runs `tests/pg_regress/tpch_tiny.sql` (including TPC-H Q20 nested IN + correlated scalar
/// subquery) in-process on both Row and Column storage, asserting zero errors and exact parity so
/// regressions surface locally even without PostgreSQL 19 installed.
#[test]
fn pg_regress_tpch_tiny_row_column_parity_smoke() {
    let stmts = split_sql_script(include_str!("../../../../tests/pg_regress/tpch_tiny.sql"));
    assert!(stmts.len() >= 20, "expected full tpch_tiny script");

    type QueryOut = (String, Vec<(String, DataType)>, Vec<Vec<Value>>);
    let run = |storage: rizzdb_txn::RowStorage| -> Vec<QueryOut> {
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(0x70C4_0001)), cfg).unwrap();
        let mut results = Vec::new();
        for sql in &stmts {
            if let SqlResult::Query(rs) = execute_sql(&engine, sql)
                .unwrap_or_else(|e| panic!("tpch_tiny failed on {storage:?} for `{sql}`: {e}"))
            {
                results.push((sql.clone(), rs.columns().to_vec(), rs.to_rows()));
            }
        }
        results
    };

    let row_results = run(rizzdb_txn::RowStorage::Lsm);
    let col_results = run(rizzdb_txn::RowStorage::Column);
    assert_eq!(row_results.len(), col_results.len());
    assert!(!row_results.is_empty());
    for ((sql, r_cols, r_rows), (_, c_cols, c_rows)) in row_results.iter().zip(&col_results) {
        assert_eq!(r_cols, c_cols, "column types differ for `{sql}`");
        assert_eq!(r_rows, c_rows, "rows differ for `{sql}`");
    }
}
