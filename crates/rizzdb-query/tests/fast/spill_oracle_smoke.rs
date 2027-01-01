//! Fast `[profile.ci]` smoke check for the spill-equivalence & `MemoryManager` differential oracle
//! (`ADR-0080`, `ADR-0088`, `ADR-0089`).

#[path = "../spill_oracle_harness/mod.rs"]
mod spill_oracle_harness;

use rizzdb_txn::RowStorage;

#[test]
fn spill_equivalence_and_memory_manager_smoke_row() {
    rizzdb_seed::for_seeds([0x5B11_0001u64], |seed| {
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            RowStorage::Lsm,
            spill_oracle_harness::SpillScale::SMOKE,
        );
    });
}

#[test]
fn spill_equivalence_and_memory_manager_smoke_column() {
    rizzdb_seed::for_seeds([0x5B11_C010u64], |seed| {
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            RowStorage::Column,
            spill_oracle_harness::SpillScale::SMOKE,
        );
    });
}

#[test]
fn pre_agg_join_fallback_and_monotonic_deque_budget_row() {
    rizzdb_seed::for_seeds([0x5B11_0002u64], |seed| {
        spill_oracle_harness::run_pre_agg_join_fallback_and_monotonic_deque_budget(
            seed,
            RowStorage::Lsm,
        );
    });
}

#[test]
fn pre_agg_join_fallback_and_monotonic_deque_budget_column() {
    rizzdb_seed::for_seeds([0x5B11_C012u64], |seed| {
        spill_oracle_harness::run_pre_agg_join_fallback_and_monotonic_deque_budget(
            seed,
            RowStorage::Column,
        );
    });
}

/// Simulated allocation failure (`MemoryManager::set_fail_allocations`) on SQL query execution
/// returns `Error::MemoryBudgetExceeded` cleanly without leaking memory reservations or spill
/// files, and leaves the engine healthy for subsequent queries and writes.
#[test]
fn sql_query_bounded_allocation_failure_leaves_zero_leaks_and_recovers() {
    use std::sync::Arc;

    use rizzdb_core::{Error, MemoryClass};
    use rizzdb_log::{SimVfs, Vfs};
    use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, execute_sql, prepare_sql};
    use rizzdb_txn::{Engine, EngineConfig};

    let vfs = SimVfs::new(0xA110_C002);
    let engine = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            ..EngineConfig::default()
        },
    )
    .expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, grp BIGINT, payload TEXT)",
    )
    .expect("create table");
    // Seed > FREE_BYTES (256 KiB) of row data so the query charges QueryMemoryPool -> MemoryManager.
    let mut vals = Vec::with_capacity(500);
    for i in 0..500i64 {
        vals.push(format!(
            "({i}, {}, 'val-{i:04}-{}')",
            i % 17,
            "a".repeat(800)
        ));
    }
    for chunk in vals.chunks(100) {
        execute_sql(
            &engine,
            &format!("INSERT INTO t VALUES {}", chunk.join(", ")),
        )
        .expect("seed rows");
    }

    let mm = engine.memory_manager();
    let pool = QueryMemoryPool::with_manager(4 * 1024 * 1024, Arc::clone(&mm));
    let prep = prepare_sql(
        "SELECT grp, COUNT(*), STRING_AGG(payload, ',') FROM t GROUP BY grp ORDER BY grp",
    )
    .expect("prepare");

    mm.set_fail_allocations(true);
    let st = Arc::new(Statement::new().metered(Some(&pool)));
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep.stream_query(&ro, &[], |_item| Ok(())))
        .expect_err("query must fail with MemoryBudgetExceeded under simulated OOM");
    drop(ro);
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
    assert_eq!(pool.used(), 0, "QueryMemoryPool leaked bytes on OOM");
    assert_eq!(
        mm.used(MemoryClass::Query),
        0,
        "MemoryManager(Query) leaked bytes on OOM"
    );
    let leaked: Vec<String> = vfs
        .list()
        .expect("vfs list")
        .into_iter()
        .filter(|name| rizzdb_log::checkpoint::is_query_spill_name(name))
        .collect();
    assert!(leaked.is_empty(), "spill files leaked on OOM: {leaked:?}");

    mm.set_fail_allocations(false);
    let st_ok = Arc::new(Statement::new().metered(Some(&pool)));
    let ro_ok = engine.begin_read_only();
    let mut rows = 0usize;
    st_ok
        .run(&ro_ok, || {
            prep.stream_query(&ro_ok, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    rows += b.len();
                }
                Ok(())
            })
        })
        .expect("query succeeds once simulated OOM clears");
    drop(ro_ok);
    assert_eq!(rows, 17);
    assert_eq!(pool.used(), 0);
    assert_eq!(mm.used(MemoryClass::Query), 0);
}

/// Metamorphic SQL spill-equivalence oracle comparing `write_set_spill_bytes = 256` against `4 MiB`
/// across both `RowStorage::Lsm` and `RowStorage::Column` (`docs/internals/mvcc-and-transactions.md`):
/// - uncommitted inserts, updates, deletes, and `SAVEPOINT` + `ROLLBACK TO SAVEPOINT` over spilled
///   committed rows must produce bit-identical SQL query results across full scans, PK ranges,
///   ordered indexes, bitmap indexes, JSON bitmap indexes, FTS indexes, and facets;
/// - `DELETE FROM parent` MUST reject when an uncommitted spilled child row references that parent
///   (and succeed once that spilled child row is deleted).
#[test]
fn sql_write_set_spill_metamorphic_read_your_writes_and_fk_oracle() {
    use std::sync::Arc;

    use rizzdb_core::{Error, Value};
    use rizzdb_log::{SimVfs, Vfs};
    use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
    use rizzdb_txn::{Engine, EngineConfig};

    fn run_trace(storage: RowStorage, spill_bytes: usize) -> Vec<(String, Vec<Vec<Value>>)> {
        let vfs = Arc::new(SimVfs::new(0x5B11_0102));
        let engine = Engine::create(
            vfs.clone(),
            EngineConfig {
                row_storage: storage,
                write_set_spill_bytes: spill_bytes,
                ..EngineConfig::default()
            },
        )
        .expect("create engine");

        execute_sql(
            &engine,
            "CREATE TABLE parent (
                id BIGINT PRIMARY KEY,
                tag TEXT NOT NULL,
                score BIGINT NOT NULL,
                doc JSONB NOT NULL,
                note TEXT NOT NULL
            )",
        )
        .expect("create parent");
        execute_sql(&engine, "CREATE INDEX idx_p_score ON parent (score, id)").expect("ordered ix");
        execute_sql(
            &engine,
            "CREATE INDEX idx_p_tag ON parent USING BITMAP (tag)",
        )
        .expect("bitmap ix");
        execute_sql(
            &engine,
            "CREATE INDEX idx_p_doc ON parent USING BITMAP (doc)",
        )
        .expect("jbm ix");
        execute_sql(&engine, "CREATE FULLTEXT INDEX idx_p_fts ON parent (note)").expect("fts ix");
        execute_sql(
            &engine,
            "CREATE TABLE child (
                cid BIGINT PRIMARY KEY,
                pid BIGINT NOT NULL REFERENCES parent(id),
                pad TEXT NOT NULL
            )",
        )
        .expect("create child");

        // Seed committed rows in parent and child.
        let mut parent_vals = Vec::new();
        for i in 1..=20i64 {
            let tag = match i % 4 {
                0 => "alpha",
                1 => "beta",
                2 => "gamma",
                _ => "delta",
            };
            let kind = if i % 2 == 0 { "hot" } else { "cold" };
            let note = if i % 3 == 0 {
                format!("committed ruby record {i}")
            } else {
                format!("committed quartz record {i}")
            };
            parent_vals.push(format!(
                "({i}, '{tag}', {}, '{{\"kind\":\"{kind}\",\"tier\":{}}}'::jsonb, '{note}')",
                i * 10,
                i % 3
            ));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO parent VALUES {}", parent_vals.join(", ")),
        )
        .expect("seed parent");
        execute_sql(
            &engine,
            "INSERT INTO child VALUES (1, 1, 'seed-child-1'), (2, 2, 'seed-child-2')",
        )
        .expect("seed child");

        let query_rows = |tx: &mut rizzdb_txn::Txn<'_>, sql: &str| -> Vec<Vec<Value>> {
            match execute_sql_in_txn(tx, sql).expect(sql) {
                SqlResult::Query(q) => q.rows().map(|r| r.to_vec()).collect(),
                other => panic!("expected query result for `{sql}`, got {other:?}"),
            }
        };

        let mut trace = Vec::new();
        let mut tx = engine.begin();

        // 1. Mutate parent & child heavily enough to spill multiple runs at spill_bytes = 256.
        let pad = "p".repeat(160);
        for i in 21..=45i64 {
            let tag = if i % 2 == 0 { "alpha" } else { "omega" };
            let kind = if i % 3 == 0 { "hot" } else { "warm" };
            let note = if i % 2 == 0 {
                format!("spilled ruby item {i} {pad}")
            } else {
                format!("spilled emerald item {i} {pad}")
            };
            execute_sql_in_txn(
                &mut tx,
                &format!(
                    "INSERT INTO parent VALUES ({i}, '{tag}', {}, '{{\"kind\":\"{kind}\",\"tier\":9}}'::jsonb, '{note}')",
                    i * 10
                ),
            )
            .expect("insert parent");
        }
        // Update & delete committed parent rows so spilled runs contain Updates & Deletes.
        execute_sql_in_txn(
            &mut tx,
            &format!("UPDATE parent SET tag = 'omega', score = 999, doc = '{{\"kind\":\"hot\",\"tier\":7}}'::jsonb, note = 'updated ruby {pad}' WHERE id IN (3, 4, 5)"),
        )
        .expect("update committed parents");
        execute_sql_in_txn(&mut tx, "DELETE FROM parent WHERE id IN (6, 7, 8)")
            .expect("delete committed parents");

        // 2. Savepoint rollback over spilled committed rows (tests WriteOp::Cancelled handling).
        let sp = tx.savepoint();
        execute_sql_in_txn(
            &mut tx,
            &format!("UPDATE parent SET tag = 'rolled_back', note = 'rolled ruby {pad}' WHERE id IN (9, 10, 11)"),
        )
        .expect("update under savepoint");
        execute_sql_in_txn(&mut tx, "DELETE FROM parent WHERE id IN (12, 13, 14)")
            .expect("delete under savepoint");
        execute_sql_in_txn(
            &mut tx,
            &format!("INSERT INTO parent VALUES (999, 'rolled_back', 1, '{{\"kind\":\"hot\"}}'::jsonb, 'rolled ruby {pad}')"),
        )
        .expect("insert under savepoint");
        tx.rollback_to(sp);

        // 3. Insert spilled child rows referencing parent 15 (kept) and parent 16 (later deleted).
        for c in 100..=115i64 {
            let pid = if c == 100 {
                15
            } else if c == 101 {
                16
            } else {
                17
            };
            execute_sql_in_txn(
                &mut tx,
                &format!("INSERT INTO child VALUES ({c}, {pid}, 'spilled-child-{c}-{pad}')"),
            )
            .expect("insert spilled child");
        }
        // Delete the spilled child for parent 16 so parent 16 becomes deletable.
        execute_sql_in_txn(&mut tx, "DELETE FROM child WHERE cid = 101")
            .expect("delete spilled child for parent 16");

        // 4. Verify spilling actually occurred iff spill_bytes == 256 (positive-proof probe).
        let spill_files: Vec<_> = vfs
            .list()
            .expect("list vfs")
            .into_iter()
            .filter(|n| n.starts_with("txn-spill-"))
            .collect();
        assert_eq!(
            !spill_files.is_empty(),
            spill_bytes == 256,
            "unexpected spill file state for spill_bytes={spill_bytes}: {spill_files:?}"
        );

        // 5. FK parent-delete enforcement MUST see spilled child row for parent 15!
        let fk_err = execute_sql_in_txn(&mut tx, "DELETE FROM parent WHERE id = 15")
            .expect_err("DELETE FROM parent must fail when spilled child references parent 15");
        assert!(
            matches!(fk_err, Error::ForeignKeyViolation(_)),
            "expected ForeignKeyViolation (spill_bytes={spill_bytes}), got {fk_err:?}"
        );
        // Deleting parent 16 MUST succeed because its spilled child (cid=101) was deleted.
        let del_p16 = execute_sql_in_txn(&mut tx, "DELETE FROM parent WHERE id = 16")
            .expect("DELETE FROM parent 16 should succeed after deleting its spilled child");
        assert!(matches!(del_p16, SqlResult::Affected(1)));

        // 5. Run queries exercising every access path inside the spilled transaction.
        let queries = [
            "SELECT id, tag, score FROM parent ORDER BY id",
            "SELECT id, tag FROM parent WHERE id BETWEEN 5 AND 25 ORDER BY id",
            "SELECT id, score FROM parent WHERE score >= 150 AND score <= 300 ORDER BY score, id",
            "SELECT id FROM parent WHERE tag = 'omega' ORDER BY id",
            "SELECT tag, COUNT(*) FROM parent GROUP BY tag ORDER BY tag",
            "SELECT id FROM parent WHERE doc ->> 'kind' = 'hot' ORDER BY id",
            "SELECT id FROM parent WHERE fts_match('ruby') ORDER BY id",
            "SELECT cid, pid FROM child ORDER BY cid",
        ];
        for sql in queries {
            trace.push((format!("uncommitted: {sql}"), query_rows(&mut tx, sql)));
        }

        tx.commit().expect("commit spilled txn");

        let mut ro = engine.begin();
        for sql in queries {
            trace.push((format!("committed: {sql}"), query_rows(&mut ro, sql)));
        }
        drop(ro);
        trace
    }

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let baseline = run_trace(storage, 4 * 1024 * 1024);
        let spilled = run_trace(storage, 256);
        assert_eq!(
            baseline.len(),
            spilled.len(),
            "trace length mismatch for {storage:?}"
        );
        for ((label_a, rows_a), (label_b, rows_b)) in baseline.iter().zip(&spilled) {
            assert_eq!(label_a, label_b);
            assert_eq!(
                rows_a, rows_b,
                "metamorphic spill mismatch on {storage:?} at `{label_a}`"
            );
        }
    }
}
