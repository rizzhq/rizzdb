//! Parameterized `Resources` and `Charge` contract verification, lock-free `BoundedAlloc`
//! admission + out-of-allocator soft-limit reclamation, `AggState` pre-charge/materialization
//! call-sequence oracle, and unmetered/cancellation bypass regressions (`ADR-0080`, `ADR-0113`,
//! `ADR-0119`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::{OnIndexCancelResources, Reservation, Resources, Unmetered};
use rizzdb_core::{
    DataType, Error, Json, MemoryClass, MemoryManager, MemoryShares, Result, TrackedVec, Value,
    normalize_json_tracked, reconstruct_json_row_tracked, shred_json_batch_tracked,
};
use rizzdb_exec::agg::{AggState, Charge, SoftCharge};
use rizzdb_exec::ctx::QueryCtx;
use rizzdb_log::SimVfs;
use rizzdb_query::{
    QueryMemoryPool, SqlResult, Statement, execute_sql, execute_sql_with, prepare_sql,
};
use rizzdb_txn::{Engine, EngineConfig, Maintenance};

/// Parameterized contract assertions shared across every bounded [`Resources`] implementation.
fn assert_bounded_resources_contract(
    label: &str,
    res: &dyn Resources,
    exact_cap: usize,
    live_used: impl Fn() -> usize,
) {
    assert!(res.metered(), "{label}: must report metered()");
    assert!(
        res.statement().is_some(),
        "{label}: statement() must return a non-default SharedResources"
    );
    assert!(
        res.tracked_resources().is_some(),
        "{label}: tracked_resources() must return a non-default SharedResources"
    );
    res.check_cancel().expect("fresh resources not cancelled");
    assert_eq!(
        res.remaining_bytes(),
        Some(exact_cap),
        "{label}: initial remaining_bytes"
    );

    // Zero-byte operations are no-ops.
    res.reserve(0).unwrap();
    assert!(res.try_reserve(0).unwrap());
    assert!(res.try_claim_lock_free(0));
    res.release(0);
    res.release_lock_free(0);
    assert_eq!(live_used(), 0, "{label}: zero-byte ops must not charge");

    // Partial reserve + release round-trip.
    let half = exact_cap / 2;
    res.reserve(half).unwrap();
    assert_eq!(live_used(), half, "{label}: reserve({half})");
    assert_eq!(
        res.remaining_bytes(),
        Some(exact_cap - half),
        "{label}: remaining after reserve"
    );

    // `try_reserve` past limit returns Ok(false) without latching failure or mutating used.
    assert!(
        !res.try_reserve(exact_cap).unwrap(),
        "{label}: try_reserve past limit must return Ok(false)"
    );
    assert_eq!(
        live_used(),
        half,
        "{label}: refused try_reserve must not leak"
    );
    res.check_cancel()
        .expect("refused try_reserve must not latch");

    // Lock-free `TrackedVec` admission and drop refund.
    {
        let mut tv: TrackedVec<u8> = TrackedVec::new_query(res.tracked_resources());
        tv.try_reserve_exact(64).unwrap();
        assert!(
            live_used() >= half + 64,
            "{label}: TrackedVec must charge through tracked_resources()"
        );
        assert!(
            tv.try_reserve_exact(exact_cap * 2).is_err(),
            "{label}: oversized TrackedVec growth must be refused"
        );
    }
    assert_eq!(
        live_used(),
        half,
        "{label}: TrackedVec drop must release all bytes"
    );

    // Release returns live usage to 0.
    res.release(half);
    assert_eq!(live_used(), 0, "{label}: release must return to 0");
    assert_eq!(
        res.remaining_bytes(),
        Some(exact_cap),
        "{label}: remaining restored to cap"
    );
}

#[test]
fn parameterized_resources_contract_across_all_query_implementations() {
    // 1. Unmetered
    let u = Unmetered { micros: 0 };
    assert!(!u.metered());
    assert_eq!(u.remaining_bytes(), None);
    u.reserve(10_000).unwrap();
    assert!(u.try_reserve(10_000).unwrap());
    assert!(u.try_claim_lock_free(10_000));
    u.release(10_000);
    u.release_lock_free(10_000);
    u.check_cancel().unwrap();

    // 2. QueryMemoryPool
    let pool = QueryMemoryPool::new(4_096);
    assert_bounded_resources_contract("QueryMemoryPool", pool.as_ref(), 4_096, || pool.used());

    // 3. Statement (via `QueryMemoryPool::statement` with eager `self_weak`, zero free allowance)
    let st = Statement::new()
        .metered(Some(&pool))
        .without_free_allowance()
        .into_arc();
    assert!(
        st.statement().is_some(),
        "Statement::into_arc must eagerly initialize self_weak before shared() is called"
    );
    assert_bounded_resources_contract("Statement", st.as_ref(), 4_096, || pool.used());
    // `fresh_for_retry` must also eagerly initialize `self_weak`.
    let retry = st.fresh_for_retry();
    assert!(retry.statement().is_some());
    assert!(retry.tracked_resources().is_some());

    // 4. QueryCtx (standalone via QueryCtx::new)
    let ctx = QueryCtx::new(4_096, 42);
    assert_bounded_resources_contract("QueryCtx", &ctx, 4_096, || ctx.used());

    // 5. OnIndexCancelResources wrapping QueryMemoryPool
    let wrapped = Arc::new(OnIndexCancelResources::wrapping(
        pool.clone() as Arc<dyn Resources + Send + Sync>,
        u64::MAX,
    ));
    assert_bounded_resources_contract(
        "OnIndexCancelResources(QueryMemoryPool)",
        wrapped.as_ref(),
        4_096,
        || pool.used(),
    );
    // Trip OnIndexCancelResources on the 2nd check_cancel.
    let tripping = OnIndexCancelResources::new(2);
    tripping.check_cancel().unwrap();
    assert!(matches!(
        tripping.check_cancel(),
        Err(Error::QueryCancelled { .. })
    ));
}

#[test]
fn query_memory_pool_usize_max_overflow_never_corrupts_used() {
    let pool = QueryMemoryPool::new(usize::MAX);
    Resources::reserve(pool.as_ref(), 100).unwrap();
    assert_eq!(pool.used(), 100);

    // `cur + bytes` overflows `usize`; previously `saturating_add` admitted `usize::MAX` then
    // rolled back `fetch_sub(usize::MAX)`, corrupting `self.used` to 0.
    let err = Resources::reserve(pool.as_ref(), usize::MAX).unwrap_err();
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on usize overflow, got {err:?}"
    );
    assert_eq!(
        pool.used(),
        100,
        "overflow refusal must leave existing reservation intact"
    );
    assert!(!pool.try_claim_lock_free(usize::MAX));
    assert_eq!(pool.used(), 100);

    Resources::release(pool.as_ref(), 100);
    assert_eq!(pool.used(), 0);
}

#[test]
fn bounded_alloc_query_backing_is_lock_free_and_reclaims_outside_allocator() {
    let shares = MemoryShares::from_budget(128 * 1024).with_query(64 * 1024);
    let mgr = MemoryManager::with_shares(128 * 1024, shares);
    // Simulate process-allocated bytes exceeding the soft limit until the reclaim hook runs,
    // proving `BoundedAlloc::try_reclaim_for` invokes `Resources::try_reclaim_for` outside
    // `std::alloc::Allocator` for `BoundedBacking::Query`.
    let proc_alloc = Arc::new(std::sync::atomic::AtomicU64::new(32 * 1024));
    let proc_for_hook = Arc::clone(&proc_alloc);
    mgr.set_process_allocated_hook(Arc::new(move || proc_for_hook.load(Ordering::Relaxed)));
    let reclaimed = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(mgr.slot(MemoryClass::Cache));
    cache.set(16 * 1024);
    let cache_for_hook = Arc::downgrade(&cache);
    let reclaimed_for_hook = Arc::clone(&reclaimed);
    let proc_for_reclaim = Arc::clone(&proc_alloc);
    mgr.set_reclaim_hook(Arc::new(move || {
        reclaimed_for_hook.fetch_add(1, Ordering::Relaxed);
        if let Some(cache) = cache_for_hook.upgrade() {
            cache.set(0);
        }
        proc_for_reclaim.store(16 * 1024, Ordering::Relaxed);
    }));
    mgr.set_soft_process_limit(24 * 1024);

    let pool = QueryMemoryPool::with_manager(64 * 1024, Arc::clone(&mgr));
    let st = Statement::new()
        .metered(Some(&pool))
        .without_free_allowance()
        .into_arc();

    let mut tv: TrackedVec<u8> = TrackedVec::new_query(st.tracked_resources());
    tv.try_reserve_exact(4_096).unwrap();
    assert!(
        reclaimed.load(Ordering::Relaxed) >= 1,
        "TrackedVec::try_reserve_exact must trigger out-of-allocator soft-limit reclaim via BoundedBacking::Query"
    );
    assert_eq!(mgr.used(MemoryClass::Cache), 0);
    assert!(pool.used() >= 4_096);
    drop(tv);
    drop(st);
    assert_eq!(pool.used(), 0);
    assert_eq!(mgr.used(MemoryClass::Query), 0);
}

#[test]
fn lock_free_statement_and_pool_concurrent_stress_leaks_zero_bytes() {
    let pool = QueryMemoryPool::new(1024 * 1024);
    let st = Statement::new()
        .metered(Some(&pool))
        .without_free_allowance()
        .into_arc();

    std::thread::scope(|scope| {
        for _ in 0..4 {
            let st_ref = Arc::clone(&st);
            scope.spawn(move || {
                for _ in 0..100 {
                    let mut tv: TrackedVec<u64> = TrackedVec::new_query(st_ref.tracked_resources());
                    let _ = tv.try_reserve_exact(64);
                    for i in 0..64 {
                        let _ = tv.try_push(i);
                    }
                    st_ref.reserve(128).unwrap();
                    st_ref.release(128);
                }
            });
        }
    });
    assert_eq!(st.charged(), 0);
    drop(st);
    assert_eq!(pool.used(), 0);
}

/// Recording [`Charge`] double for deterministic call-sequence verification (`ADR-0080`).
struct RecordingCharge {
    limit: usize,
    used: usize,
    calls: Vec<usize>,
    refusals: usize,
}

impl RecordingCharge {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            calls: Vec::new(),
            refusals: 0,
        }
    }
}

impl Charge for RecordingCharge {
    fn metered(&self) -> bool {
        true
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.calls.push(bytes);
        let next = self.used.saturating_add(bytes);
        if next > self.limit {
            self.refusals += 1;
            return Err(Error::MemoryBudgetExceeded {
                used: next,
                budget: self.limit,
            });
        }
        self.used = next;
        Ok(())
    }
}

#[test]
fn charge_call_sequence_pre_charges_before_insert_across_all_distinct_accumulators() {
    // Verify all 5 DISTINCT accumulators pre-charge BEFORE mutating their deduplication set:
    // admitting 1 item and refusing the 2nd must leave only 1 item in the state on `peek`/`finish`.
    let big_a = Value::text("aaaaaaaaaa");
    let big_b = Value::text("bbbbbbbbbb");

    // 1. CountDistinct
    {
        let mut rec = RecordingCharge::new(120);
        let mut st = AggState::new(AggFunc::CountDistinct);
        st.push(big_a.clone(), &mut rec).unwrap();
        // Duplicate must not charge again.
        let calls_after_first = rec.calls.len();
        st.push(big_a.clone(), &mut rec).unwrap();
        assert_eq!(rec.calls.len(), calls_after_first);
        // Second distinct value exceeds limit -> refused BEFORE insert.
        assert!(matches!(
            st.push(big_b.clone(), &mut rec),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(rec.refusals, 1);
        let mut noop = RecordingCharge::new(usize::MAX);
        assert_eq!(st.peek(&mut noop).unwrap(), Value::Int64(1));
        assert_eq!(st.finish(&mut noop).unwrap(), Value::Int64(1));
    }

    // 2. SumDistinct
    {
        let mut rec = RecordingCharge::new(48);
        let mut st = AggState::new(AggFunc::SumDistinct);
        st.push(Value::Int64(10), &mut rec).unwrap();
        st.push(Value::Int64(10), &mut rec).unwrap();
        assert!(matches!(
            st.push(Value::Int64(20), &mut rec),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        let mut noop = RecordingCharge::new(usize::MAX);
        assert_eq!(st.finish(&mut noop).unwrap(), Value::Int64(10));
    }

    // 3. AvgDistinct
    {
        let mut rec = RecordingCharge::new(48);
        let mut st = AggState::new(AggFunc::AvgDistinct);
        st.push(Value::Int64(10), &mut rec).unwrap();
        st.push(Value::Int64(10), &mut rec).unwrap();
        assert!(matches!(
            st.push(Value::Int64(30), &mut rec),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        let mut noop = RecordingCharge::new(usize::MAX);
        assert_eq!(
            st.finish(&mut noop).unwrap(),
            Value::Float64(rizzdb_core::F64::new(10.0))
        );
    }

    // 4. ArrayAggDistinct
    {
        let mut rec = RecordingCharge::new(260);
        let mut st = AggState::new(AggFunc::ArrayAggDistinct);
        st.push(big_a.clone(), &mut rec).unwrap();
        assert!(matches!(
            st.push(big_b.clone(), &mut rec),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        let mut noop = RecordingCharge::new(usize::MAX);
        let arr = st.finish(&mut noop).unwrap();
        assert_eq!(
            arr.format_text().as_deref(),
            Some("{aaaaaaaaaa}"),
            "refused second item must not appear in ArrayAggDistinct output"
        );
    }

    // 5. StringAggDistinct (ordered) + metered `finish` / `peek`
    {
        let plan = rizzdb_sql::PlanAgg::StringAgg {
            expr: rizzdb_sql::TypedExpr::Literal(
                Value::Null,
                rizzdb_sql::ExprType::Known(DataType::Text),
            ),
            delim: rizzdb_sql::TypedExpr::Literal(
                Value::text(","),
                rizzdb_sql::ExprType::Known(DataType::Text),
            ),
            distinct: true,
            filter: None,
            order_by: vec![rizzdb_sql::BoundWindowOrder {
                expr: rizzdb_sql::TypedExpr::Literal(
                    Value::Int64(0),
                    rizzdb_sql::ExprType::Known(DataType::Int64),
                ),
                order: rizzdb_core::ast::Order::Asc,
            }],
        };
        let mut rec = RecordingCharge::new(200);
        let mut st = AggState::for_plan(&plan);
        st.push_string_agg_ordered(
            big_a.clone(),
            Value::text(","),
            vec![Value::Int64(2)],
            &mut rec,
        )
        .unwrap();
        assert!(matches!(
            st.push_string_agg_ordered(
                big_b.clone(),
                Value::text(","),
                vec![Value::Int64(1)],
                &mut rec,
            ),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        // `peek` and `finish` must charge the materialized output length BEFORE allocating.
        let mut tiny_finish = RecordingCharge::new(5);
        assert!(matches!(
            st.peek(&mut tiny_finish),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tiny_finish.calls, vec![10]);

        let mut ok_finish = RecordingCharge::new(64);
        assert_eq!(st.peek(&mut ok_finish).unwrap(), big_a);
        assert_eq!(st.finish(&mut ok_finish).unwrap(), big_a);
    }

    // 6. Verify production `Reservation` and `SoftCharge` implement `Charge` cleanly without
    //    latching statement OOM on `SoftCharge` refusal.
    {
        let pool = QueryMemoryPool::new(96);
        let st = Statement::new()
            .metered(Some(&pool))
            .without_free_allowance()
            .into_arc();
        let mut res = Reservation::new(st.as_ref());
        assert!(res.metered());
        let mut agg = AggState::new(AggFunc::CountDistinct);
        agg.push(Value::Int64(1), &mut res).unwrap();

        let mut soft = SoftCharge::new(&mut res);
        assert!(soft.metered());
        let mut hit = false;
        for i in 2..20 {
            if agg.push(Value::Int64(i), &mut soft).is_err() {
                hit = true;
                break;
            }
        }
        assert!(hit && soft.hit(), "SoftCharge must report hit on refusal");
        st.check_cancel()
            .expect("SoftCharge refusal must not latch Statement OOM");
        drop(res);
        assert_eq!(pool.used(), 0);
    }
}

#[test]
fn closed_bypasses_create_table_default_engine_exec_correlated_like_and_tracked_json() {
    // 1. `CREATE TABLE ... DEFAULT repeat('a', ...)` must honor the active Statement budget
    //    (512 KiB exceeds FREE_BYTES 256 KiB + 64 KiB pool).
    {
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..Default::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(101)), cfg).unwrap();
        let pool = QueryMemoryPool::new(64 * 1024);
        let st = Statement::new().metered(Some(&pool)).into_arc();
        let err = execute_sql_with(
            &engine,
            "CREATE TABLE t_def (id BIGINT PRIMARY KEY, pad TEXT DEFAULT repeat('a', 524288));",
            &st,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "CREATE TABLE DEFAULT must charge active Statement, got {err:?}"
        );
        drop(st);
        assert_eq!(pool.used(), 0);
    }

    // 2. `execute_sql` and `PreparedSql::execute` must meter through `engine.memory_manager()`.
    {
        let mut cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..Default::default()
        };
        // `memory_budget = 1 MiB` gives `MemoryClass::Query` a fixed 128 KiB share (2/16).
        cfg.lsm.memory_budget = 1024 * 1024;
        let engine = Engine::create(Arc::new(SimVfs::new(102)), cfg).unwrap();
        let err = execute_sql(&engine, "SELECT repeat('x', 524288);").unwrap_err();
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "execute_sql must enforce engine MemoryManager Query share, got {err:?}"
        );
        let prep = prepare_sql("SELECT repeat('x', 524288);").unwrap();
        let err2 = prep.execute(&engine, &[]).unwrap_err();
        assert!(
            matches!(err2, Error::MemoryBudgetExceeded { .. }),
            "PreparedSql::execute must enforce engine MemoryManager Query share, got {err2:?}"
        );
        assert_eq!(engine.memory_manager().used(MemoryClass::Query), 0);
    }

    // 3. Correlated subquery with `LIKE` (`TextFilter`) must observe cancellation via fresh
    //    per-scan filter cells in `Correlated::eval_row`.
    {
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..Default::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(103)), cfg).unwrap();
        execute_sql(&engine, "CREATE TABLE o (id BIGINT PRIMARY KEY);").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE i (id BIGINT PRIMARY KEY, body TEXT);",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO o SELECT g FROM generate_series(1, 5) g;",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO i SELECT g, 'prefix_' || CAST(g AS TEXT) || '_suffix' FROM generate_series(1, 100) g;",
        )
        .unwrap();

        // Sanity: uncancelled correlated LIKE returns exact results.
        let ok = execute_sql(
            &engine,
            "SELECT o.id, (SELECT COUNT(*) FROM i WHERE i.id > o.id AND i.body LIKE '%5%') FROM o ORDER BY o.id;",
        )
        .unwrap();
        assert!(matches!(ok, SqlResult::Query(rs) if rs.row_count() == 5));

        // Pre-tripped OnIndex cancel failpoint must cancel inside the correlated subquery scan.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let st = Statement::new()
            .with_cancel_flag(Arc::clone(&cancel_flag))
            .with_cancel_on_index(3)
            .into_arc();
        let err = execute_sql_with(
            &engine,
            "SELECT o.id, (SELECT COUNT(*) FROM i WHERE i.id > o.id AND i.body LIKE '%5%') FROM o ORDER BY o.id;",
            &st,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::QueryCancelled { .. }),
            "correlated LIKE scan must honor cancellation, got {err:?}"
        );
    }

    // 4. Tracked JSON entrypoints (`Json::parse_tracked`, `normalize_json_tracked`,
    //    `shred_json_batch_tracked`, `reconstruct_json_row_tracked`) enforce tight budgets.
    {
        let pool = QueryMemoryPool::new(64);
        let st = Statement::new()
            .metered(Some(&pool))
            .without_free_allowance()
            .into_arc();
        let res = st.tracked_resources();
        let big_non_canonical = format!(
            "{{ {} }}",
            (0..64)
                .map(|i| format!("\"k{i:03}\": {i}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(matches!(
            normalize_json_tracked(&big_non_canonical, res.clone()),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            Json::parse_tracked(&big_non_canonical, res.clone()),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        let doc = Json::parse(&big_non_canonical).unwrap();
        assert!(matches!(
            shred_json_batch_tracked(&[&doc], 16, res.clone()),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            reconstruct_json_row_tracked(&[("extra", Value::Int64(1))], Some(&doc), res),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        drop(st);
        assert_eq!(pool.used(), 0);
    }
}

#[test]
fn hash_seed_randomization_simvfs_determinism_and_operator_cancel() {
    let cfg = || EngineConfig {
        maintenance: Maintenance::Manual,
        ..Default::default()
    };

    // 1. Distinct ephemeral engines draw distinct hash seeds and per-statement seeds.
    let eph1 = Engine::create(Arc::new(SimVfs::new_ephemeral()), cfg()).unwrap();
    let eph2 = Engine::create(Arc::new(SimVfs::new_ephemeral()), cfg()).unwrap();
    assert_ne!(eph1.hash_seed(), eph2.hash_seed());
    assert_ne!(eph1.next_stmt_hash_seed(), eph2.next_stmt_hash_seed());
    assert_ne!(eph1.next_stmt_hash_seed(), eph1.next_stmt_hash_seed());

    // 2. Identical SimVfs::new(seed) engines produce identical seeds and query output order.
    let setup = |engine: &Engine| {
        execute_sql(engine, "CREATE TABLE a (id BIGINT PRIMARY KEY, k TEXT);").unwrap();
        execute_sql(engine, "CREATE TABLE b (id BIGINT PRIMARY KEY, k TEXT);").unwrap();
        execute_sql(
            engine,
            "INSERT INTO a SELECT g, 'g_' || CAST(g % 500 AS TEXT) FROM generate_series(1, 2000) g;",
        )
        .unwrap();
        execute_sql(
            engine,
            "INSERT INTO b SELECT g, 'g_' || CAST(g % 500 AS TEXT) FROM generate_series(1, 500) g;",
        )
        .unwrap();
    };
    let sim1 = Engine::create(Arc::new(SimVfs::new(0x5eed_1234)), cfg()).unwrap();
    let sim2 = Engine::create(Arc::new(SimVfs::new(0x5eed_1234)), cfg()).unwrap();
    assert_eq!(sim1.hash_seed(), sim2.hash_seed());
    assert_eq!(sim1.next_stmt_hash_seed(), sim2.next_stmt_hash_seed());
    setup(&sim1);
    setup(&sim2);

    let rows_of = |res: SqlResult| match res {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<_>>(),
        other => panic!("expected query result, got {other:?}"),
    };
    let gb_sql = "SELECT k, COUNT(*) FROM a GROUP BY k;";
    let hj_sql = "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k;";
    let win_sql = "SELECT COUNT(DISTINCT k) OVER () FROM a;";
    assert_eq!(
        rows_of(execute_sql(&sim1, gb_sql).unwrap()),
        rows_of(execute_sql(&sim2, gb_sql).unwrap())
    );
    assert_eq!(
        rows_of(execute_sql(&sim1, hj_sql).unwrap()),
        rows_of(execute_sql(&sim2, hj_sql).unwrap())
    );
    let win_rows = rows_of(execute_sql(&sim1, win_sql).unwrap());
    assert_eq!(win_rows.len(), 2_000);
    assert_eq!(win_rows[0], vec![Value::Int64(500)]);
    assert_eq!(win_rows, rows_of(execute_sql(&sim2, win_sql).unwrap()));

    // 3. Large HashJoin, GROUP BY, and windowed DISTINCT builds honor cooperative cancellation.
    for sql in [gb_sql, hj_sql, win_sql] {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let st = Statement::new()
            .with_cancel_flag(Arc::clone(&cancel_flag))
            .with_cancel_on_index(2)
            .into_arc();
        let err = execute_sql_with(&sim1, sql, &st).unwrap_err();
        assert!(
            matches!(err, Error::QueryCancelled { .. }),
            "{sql} must honor cancellation, got {err:?}"
        );
    }

    // 4. SQL texts exceeding 64 KiB execute cleanly via PlanCache bypass.
    let padding = " ".repeat(rizzdb_exec::cache::MAX_PLAN_CACHE_SQL_BYTES + 128);
    let padded_select = format!("SELECT 42{padding}");
    assert!(padded_select.len() > rizzdb_exec::cache::MAX_PLAN_CACHE_SQL_BYTES);
    let res = execute_sql(&sim1, &padded_select).unwrap();
    assert_eq!(rows_of(res), vec![vec![Value::Int32(42)]]);
}
