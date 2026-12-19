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
