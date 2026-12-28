//! Deterministic step-by-step `OnIndex(k)` `MemoryManager` OOM and `Resources` Cancel failpoint
//! sweeps (`refs/pebble/internal/dsl/predicates.go`, `refs/pebble/vfs/errorfs/errorfs.go`).
//!
//! Sweeps `k = 1..=N` across Spill (`ORDER BY`/`GROUP BY`/`HASH JOIN`/`DISTINCT`), `PreAggJoin`,
//! `Window`, `CREATE INDEX` (`ORDERED`/`BITMAP`/`JSON BITMAP`/`FULLTEXT`), `VERIFY`, and
//! `SAVEPOINT`, verifying:
//! - zero panics across every injected step,
//! - exact zero reservation leaks (`Query`, `TxnSpill`, `MaintenanceRecovery` return to `0`),
//! - no latched or poisoned engine state (subsequent clean queries match exact baseline rows),
//! - bounded cancel latency, and
//! - strict `VERIFY` error classification (`IoError`/`QueryCancelled` never reported as
//!   `Corruption`; on-disk bit-flip never reported as clean `Ok`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use rizzdb_core::ctx::OnIndexFailpoint;
use rizzdb_core::{Error, MemoryClass, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{
    QueryMemoryPool, SessionGucs, SqlResult, SqlSession, Statement, execute_sql, execute_sql_with,
    prepare_sql,
};
use rizzdb_txn::{Engine, EngineConfig, Maintenance, RowStorage, VerifyFindingKind, VerifyOptions};

fn query_rows(engine: &Engine, sql: &str) -> Vec<Vec<Value>> {
    match execute_sql(engine, sql).unwrap() {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for `{sql}`, got {other:?}"),
    }
}

fn assert_transient_classes_zero(engine: &Engine, ctx: &str) {
    let mgr = engine.memory_manager();
    for class in [
        MemoryClass::Query,
        MemoryClass::TxnSpill,
        MemoryClass::MaintenanceRecovery,
    ] {
        assert_eq!(
            mgr.used(class),
            0,
            "{ctx}: leaked {} bytes in {class:?}",
            mgr.used(class)
        );
    }
}

fn build_star_engine(seed: u64, storage: RowStorage) -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(seed));
    let mut cfg = EngineConfig {
        row_storage: storage,
        maintenance: Maintenance::Manual,
        ..Default::default()
    };
    cfg.lsm.memory_budget = 8 * 1024 * 1024;
    let engine = Engine::create(vfs.clone(), cfg).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE dims (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, region TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE facts (\
            id BIGINT PRIMARY KEY, \
            dim_id BIGINT NOT NULL, \
            amount BIGINT NOT NULL, \
            payload TEXT NOT NULL, \
            doc JSON\
        )",
    )
    .unwrap();

    let dim_vals: Vec<String> = (1..=16)
        .map(|i| {
            let r = ["eu", "us", "apac", "latam"][i % 4];
            format!("({i}, 'grp_{:02}', '{r}')", i % 6)
        })
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO dims VALUES {}", dim_vals.join(", ")),
    )
    .unwrap();

    let pad = "p".repeat(160);
    let fact_vals: Vec<String> = (1..=160)
        .map(|i| {
            let did = (i % 16) + 1;
            let amt = ((i * 37) % 500) as i64 - 100;
            let cat = ["books", "games", "music", "tools"][i % 4];
            format!(
                "({i}, {did}, {amt}, 'row-{i:04}-{pad}', JSON '{{\"cat\":\"{cat}\",\"k\":{}}}')",
                i % 10
            )
        })
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO facts VALUES {}", fact_vals.join(", ")),
    )
    .unwrap();
    (vfs, engine)
}

#[test]
fn on_index_oom_and_cancel_sweep_spill_pre_agg_join_and_window() {
    let (_vfs, engine) = build_star_engine(0x01D3_0001, RowStorage::Lsm);
    let mgr = engine.memory_manager();

    // Tight 96 KiB QueryMemoryPool (with FREE_BYTES disabled) forces spilling in
    // Sort/Group/Window while completing cleanly when no failpoint fires.
    let spill_pool = QueryMemoryPool::with_manager(96 * 1024, Arc::clone(&mgr));
    let normal_pool = QueryMemoryPool::with_manager(512 * 1024, Arc::clone(&mgr));

    let cases: &[(&str, &str, bool)] = &[
        (
            "spill_sort",
            "SELECT id, amount, payload FROM facts ORDER BY payload DESC, id ASC LIMIT 25",
            true,
        ),
        (
            "spill_group_distinct",
            "SELECT DISTINCT dim_id, COUNT(*) AS c, SUM(amount) AS s FROM facts GROUP BY dim_id ORDER BY dim_id ASC",
            true,
        ),
        (
            "pre_agg_join",
            "SELECT d.region, COUNT(*) AS cnt, SUM(f.amount) AS total \
             FROM facts f INNER JOIN dims d ON f.dim_id = d.id \
             GROUP BY d.region ORDER BY total DESC, d.region ASC LIMIT 3",
            false,
        ),
        (
            "window_spilled",
            "SELECT id, dim_id, \
                ROW_NUMBER() OVER (PARTITION BY dim_id ORDER BY amount DESC, id ASC) AS rn, \
                SUM(amount) OVER (PARTITION BY dim_id ORDER BY amount DESC, id ASC ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS wsum \
             FROM facts ORDER BY id ASC LIMIT 40",
            true,
        ),
        (
            "recursive_cte_spilled",
            "WITH RECURSIVE r(id, pad) AS ( \
                SELECT 1, repeat('a', 4096) \
                UNION \
                SELECT id + 1, repeat('b', 4096) FROM r WHERE id < 28 \
             ) SELECT COUNT(*) FROM r",
            true,
        ),
    ];

    for &(label, sql, use_spill_pool) in cases {
        let pool = if use_spill_pool {
            &spill_pool
        } else {
            &normal_pool
        };
        let baseline = query_rows(&engine, sql);
        assert!(!baseline.is_empty(), "{label}: baseline must be non-empty");

        // 1. Measure exact reservation count N_oom for `sql`.
        mgr.arm_oom_on_index(u64::MAX, false);
        let stmt = Arc::new(
            Statement::new()
                .metered(Some(pool))
                .without_free_allowance(),
        );
        let res = execute_sql_with(&engine, sql, &stmt).unwrap();
        let n_oom = mgr.oom_failpoint_seen();
        mgr.disarm_oom_failpoint();
        let SqlResult::Query(rs) = res else {
            panic!("{label}: expected query result");
        };
        assert_eq!(rs.to_rows(), baseline, "{label}: baseline mismatch");
        drop(rs);
        drop(stmt);
        assert_transient_classes_zero(&engine, &format!("{label} baseline"));
        assert!(n_oom > 0, "{label}: expected >0 MemoryManager reservations");

        // Sweep sticky OOM k = 1..=min(N_oom, 48).
        let oom_cap = n_oom.min(48);
        let mut oom_errors = 0u64;
        for k in 1..=oom_cap {
            mgr.arm_oom_on_index(k, true);
            let s = Arc::new(
                Statement::new()
                    .metered(Some(pool))
                    .without_free_allowance(),
            );
            let out = execute_sql_with(&engine, sql, &s);
            let trips = mgr.oom_failpoint_trips();
            mgr.disarm_oom_failpoint();
            match out {
                Ok(SqlResult::Query(r)) => {
                    assert_eq!(
                        r.to_rows(),
                        baseline,
                        "{label} sticky OOM k={k}: returned wrong rows"
                    );
                }
                Err(Error::MemoryBudgetExceeded { .. }) => {
                    assert!(
                        trips >= 1,
                        "{label} sticky OOM k={k}: error without failpoint trip"
                    );
                    oom_errors += 1;
                }
                other => panic!("{label} sticky OOM k={k}: unexpected outcome {other:?}"),
            }
            drop(s);
            assert_transient_classes_zero(&engine, &format!("{label} sticky OOM k={k}"));
        }
        assert!(
            oom_errors > 0,
            "{label}: expected at least one clean MemoryBudgetExceeded across k=1..={oom_cap}"
        );

        // Sweep non-sticky one-shot OOM k = 1..=min(N_oom, 20) (exercises speculative / spill fallback).
        for k in 1..=n_oom.min(20) {
            mgr.arm_oom_on_index(k, false);
            let s = Arc::new(
                Statement::new()
                    .metered(Some(pool))
                    .without_free_allowance(),
            );
            let out = execute_sql_with(&engine, sql, &s);
            mgr.disarm_oom_failpoint();
            match out {
                Ok(SqlResult::Query(r)) => assert_eq!(
                    r.to_rows(),
                    baseline,
                    "{label} oneshot OOM k={k}: fallback returned wrong rows"
                ),
                Err(Error::MemoryBudgetExceeded { .. }) => {}
                other => panic!("{label} oneshot OOM k={k}: unexpected outcome {other:?}"),
            }
            drop(s);
            assert_transient_classes_zero(&engine, &format!("{label} oneshot OOM k={k}"));
        }

        // 2. Measure exact cancel-check count N_cancel and sweep k = 1..=min(N_cancel, 48).
        let probe_stmt = Arc::new(
            Statement::new()
                .metered(Some(pool))
                .with_cancel_on_index(u64::MAX),
        );
        let probe_res = execute_sql_with(&engine, sql, &probe_stmt).unwrap();
        let n_cancel = probe_stmt.cancel_failpoint_seen();
        let SqlResult::Query(probe_rs) = probe_res else {
            panic!("{label}: expected query result");
        };
        assert_eq!(probe_rs.to_rows(), baseline);
        drop(probe_rs);
        drop(probe_stmt);
        assert_transient_classes_zero(&engine, &format!("{label} cancel baseline"));
        assert!(n_cancel > 0, "{label}: expected >0 cancel checks");

        let cancel_cap = n_cancel.min(48);
        for k in 1..=cancel_cap {
            let s = Arc::new(Statement::new().metered(Some(pool)).with_cancel_on_index(k));
            let t0 = Instant::now();
            let out = execute_sql_with(&engine, sql, &s);
            let elapsed = t0.elapsed();
            assert!(
                matches!(out, Err(Error::QueryCancelled { .. })),
                "{label} cancel k={k}/{n_cancel}: expected QueryCancelled, got {out:?}"
            );
            assert!(
                s.cancel_failpoint_trips() >= 1,
                "{label} cancel k={k}: failpoint did not record trip"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "{label} cancel k={k}: unbounded cancel latency {elapsed:?}"
            );
            drop(s);
            assert_transient_classes_zero(&engine, &format!("{label} cancel k={k}"));
        }

        // 3. Verify zero latched/poisoned state after all failpoint sweeps.
        assert_eq!(
            query_rows(&engine, sql),
            baseline,
            "{label}: post-sweep query diverged from baseline"
        );
        assert_transient_classes_zero(&engine, &format!("{label} post-sweep"));
    }
}

#[test]
fn on_index_oom_and_cancel_sweep_create_index_and_savepoint() {
    // 1. CREATE INDEX across ORDERED, BITMAP, JSON BITMAP, FULLTEXT under OnIndex(k) OOM.
    let (_vfs, engine) = build_star_engine(0x01D3_0002, RowStorage::Lsm);
    let mgr = engine.memory_manager();
    execute_sql(&engine, "CHECKPOINT").unwrap();

    let index_ddls = [
        (
            "ordered_idx",
            "CREATE INDEX idx_f_amt ON facts USING ORDERED (amount ASC, id ASC)",
            "DROP INDEX idx_f_amt",
        ),
        (
            "bitmap_idx",
            "CREATE INDEX idx_f_did ON facts USING BITMAP (dim_id)",
            "DROP INDEX idx_f_did",
        ),
        (
            "json_bitmap_idx",
            "CREATE INDEX idx_f_doc ON facts USING BITMAP (doc)",
            "DROP INDEX idx_f_doc",
        ),
        (
            "fulltext_idx",
            "CREATE FULLTEXT INDEX idx_f_fts ON facts (payload)",
            "DROP INDEX idx_f_fts",
        ),
    ];

    for (label, create_sql, drop_sql) in index_ddls {
        // Count reservations during a clean build, then drop and sweep k = 1..=min(N, 24).
        mgr.arm_oom_on_index(u64::MAX, false);
        execute_sql(&engine, create_sql).unwrap();
        let n_oom = mgr.oom_failpoint_seen();
        mgr.disarm_oom_failpoint();
        execute_sql(&engine, drop_sql).unwrap();
        assert_transient_classes_zero(&engine, &format!("{label} baseline"));

        for k in 1..=n_oom.min(24) {
            mgr.arm_oom_on_index(k, true);
            let out = execute_sql(&engine, create_sql);
            mgr.disarm_oom_failpoint();
            match out {
                Ok(_) => {
                    execute_sql(&engine, drop_sql).unwrap();
                }
                Err(Error::MemoryBudgetExceeded { .. }) => {
                    let _ = execute_sql(&engine, drop_sql);
                }
                other => panic!("{label} OOM k={k}: unexpected outcome {other:?}"),
            }
            assert_transient_classes_zero(&engine, &format!("{label} OOM k={k}"));
        }

        // Clean retry after OOM sweep must succeed cleanly.
        execute_sql(&engine, create_sql).unwrap();
        assert_transient_classes_zero(&engine, &format!("{label} post-sweep"));
    }

    // 2. SAVEPOINT rollback under OnIndex(k) OOM and Cancel via SqlSession.
    let (_vfs2, sp_engine) = build_star_engine(0x01D3_0003, RowStorage::Lsm);
    let sp_engine = Arc::new(sp_engine);
    let sp_mgr = sp_engine.memory_manager();
    let sp_pool = QueryMemoryPool::with_manager(512 * 1024, Arc::clone(&sp_mgr));
    let mut sess = SqlSession::new(Arc::downgrade(&sp_engine), SessionGucs::default());
    let base_count = query_rows(&sp_engine, "SELECT COUNT(*) FROM facts");

    for k in 1..=20u64 {
        let mut next_id = 10_000 + (k as i64) * 10;
        sess.begin_explicit().unwrap();
        let outer_sql = prepare_sql(&format!(
            "INSERT INTO facts VALUES ({next_id}, 1, 77, 'outer-{k}', JSON '{{\"cat\":\"books\"}}')"
        ))
        .unwrap();
        sess.execute_prepared(&outer_sql, &[], false, |_, _| {
            Arc::new(Statement::new().metered(Some(&sp_pool)))
        })
        .unwrap();
        next_id += 1;
        sess.savepoint("sp1").unwrap();

        // Inject sticky OOM inside the savepoint while inserting.
        let inner_sql = prepare_sql(&format!(
            "INSERT INTO facts VALUES ({next_id}, 2, 99, 'inner-{k}', JSON '{{\"cat\":\"games\"}}')"
        ))
        .unwrap();
        sp_mgr.arm_oom_on_index(k, true);
        let inner_res = sess.execute_prepared(&inner_sql, &[], false, |_, _| {
            Arc::new(
                Statement::new()
                    .metered(Some(&sp_pool))
                    .without_free_allowance(),
            )
        });
        sp_mgr.disarm_oom_failpoint();
        if let Err(err) = inner_res {
            assert!(
                matches!(err, Error::MemoryBudgetExceeded { .. }),
                "savepoint inner OOM k={k}: unexpected {err:?}"
            );
            sess.mark_error();
            sess.rollback_to_savepoint("sp1").unwrap();
        }

        // Also inject cancel inside a nested savepoint.
        sess.savepoint("sp2").unwrap();
        let scan_sql = prepare_sql("SELECT id, amount FROM facts ORDER BY amount DESC").unwrap();
        let cancel_res = sess.execute_prepared(&scan_sql, &[], false, |_, _| {
            Arc::new(
                Statement::new()
                    .metered(Some(&sp_pool))
                    .with_cancel_on_index(k.min(4)),
            )
        });
        assert!(
            matches!(cancel_res, Err(Error::QueryCancelled { .. }) | Ok(_)),
            "savepoint cancel k={k}: unexpected {cancel_res:?}"
        );
        if cancel_res.is_err() {
            sess.mark_error();
        }

        // Rollback to `sp1` and commit the outer insert.
        sess.rollback_to_savepoint("sp1").unwrap();
        sess.commit_explicit().unwrap();
        assert_transient_classes_zero(&sp_engine, &format!("savepoint k={k}"));
    }

    let final_count = query_rows(&sp_engine, "SELECT COUNT(*) FROM facts");
    let Value::Int64(b) = base_count[0][0] else {
        panic!("expected count");
    };
    let Value::Int64(f) = final_count[0][0] else {
        panic!("expected count");
    };
    assert_eq!(
        f,
        b + 20,
        "expected exactly 20 outer inserts committed and 0 inner savepoint rows leaked"
    );
}

#[test]
fn on_index_cancel_io_and_bitflip_classification_for_verify() {
    let (vfs, engine) = build_star_engine(0x01D3_0004, RowStorage::Column);
    execute_sql(
        &engine,
        "CREATE INDEX idx_v_amt ON facts USING ORDERED (amount ASC, id ASC)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_v_did ON facts USING BITMAP (dim_id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_v_doc ON facts USING BITMAP (doc)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_v_fts ON facts (payload)",
    )
    .unwrap();
    execute_sql(&engine, "CHECKPOINT").unwrap();

    // 1. Baseline VERIFY counting exact cancel checkpoints N_cancel.
    let fp = Arc::new(OnIndexFailpoint::new());
    fp.arm(u64::MAX, true);
    let clean = engine
        .verify_with_cancel_on_index(VerifyOptions::default(), Arc::clone(&fp))
        .unwrap();
    assert!(clean.is_ok(), "baseline verify should be clean: {clean:?}");
    let n_cancel = fp.seen();
    assert!(
        n_cancel >= 4,
        "expected >= 4 verify cancel checkpoints, got {n_cancel}"
    );

    // 2. Sweep k = 1..=min(N_cancel, 64): every single k MUST return `QueryCancelled` (never
    //    `Corruption` and never clean `Ok`) and release MaintenanceRecovery memory cleanly.
    for k in 1..=n_cancel.min(64) {
        fp.arm(k, true);
        let t0 = Instant::now();
        let res = engine.verify_with_cancel_on_index(VerifyOptions::default(), Arc::clone(&fp));
        let elapsed = t0.elapsed();
        assert!(
            matches!(res, Err(Error::QueryCancelled { .. })),
            "verify cancel k={k}/{n_cancel}: must return QueryCancelled (never Corruption/Ok), got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "verify cancel k={k}: unbounded cancel latency {elapsed:?}"
        );
        assert_transient_classes_zero(&engine, &format!("verify cancel k={k}"));
    }

    // 3. I/O error classification (`EMFILE` via max open handles = 0): MUST report `Error::Io` or
    //    `VerifyFindingKind::IoError`, NEVER data corruption and NEVER clean `Ok`.
    vfs.set_max_open_handles(Some(0));
    let io_res = engine.verify(VerifyOptions::default());
    vfs.set_max_open_handles(None);
    match io_res {
        Err(Error::Io { .. }) => {}
        Ok(report) => {
            assert!(
                !report.is_ok(),
                "verify under VFS I/O fault must not return clean Ok: {report:?}"
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.kind == VerifyFindingKind::IoError),
                "verify under VFS I/O fault must classify only IoError (never Corruption): {report:?}"
            );
        }
        other => panic!("verify under VFS I/O fault returned unexpected outcome: {other:?}"),
    }
    assert_transient_classes_zero(&engine, "verify after io fault");

    // 4. Bit-flip on a flushed `.run` file MUST NEVER be reported as clean `Ok`.
    let run_file = vfs
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n.ends_with(".run"))
        .expect("expected flushed .run file");
    let run_len = usize::try_from(vfs.open_read(&run_file).unwrap().len().unwrap()).unwrap();
    assert!(vfs.corrupt_synced_bit(&run_file, run_len / 2, 0));
    let corrupt_res = engine.verify(VerifyOptions::default());
    match corrupt_res {
        Ok(report) => {
            assert!(
                !report.is_ok(),
                "verify MUST NOT report Ok(clean) after bit-flip in {run_file}: {report:?}"
            );
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.kind == VerifyFindingKind::FileCorrupted),
                "expected FileCorrupted finding after bit-flip in {run_file}: {report:?}"
            );
        }
        Err(
            Error::StorageCorrupted { .. }
            | Error::CheckpointCorrupted { .. }
            | Error::WalCorrupted { .. },
        ) => {}
        other => {
            panic!("verify after bit-flip returned unexpected non-corruption error: {other:?}")
        }
    }
    assert_transient_classes_zero(&engine, "verify after bit-flip");
}
