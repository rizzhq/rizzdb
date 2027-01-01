//! Correlated subqueries run from their one bound statement (docs/internals/query-execution.md): what a subquery reads
//! under a `WITH` item that reads the outer row is never reused for another outer row, and a
//! subquery in a grouped statement reads grouped columns only. Two subqueries with the same
//! outer values never share cached rows, wherever they sit in an expression.

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn engine() -> Engine {
    let e = Engine::create(Arc::new(SimVfs::new(4423)), EngineConfig::default()).expect("ok");
    for sql in [
        "CREATE TABLE cb_o (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE cb_i (id BIGINT PRIMARY KEY, o BIGINT)",
        "INSERT INTO cb_o VALUES (1, 2), (2, 1), (3, 0)",
        "INSERT INTO cb_i VALUES (10, 1), (11, 1), (20, 2)",
    ] {
        execute_sql(&e, sql).expect("ok");
    }
    e
}

#[test]
fn an_uncorrelated_subquery_over_a_correlated_with_item_runs_per_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, ( \
            WITH c AS (SELECT i.id FROM cb_i i WHERE i.o = o.id) \
            SELECT (SELECT MAX(id) FROM c) \
         ) FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(11)],
            vec![Value::Int64(2), Value::Int64(20)],
            vec![Value::Int64(3), Value::Null],
        ]
    );
}

#[test]
fn limit_and_table_function_arguments_read_the_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, \
            (SELECT COUNT(*) FROM (SELECT i.id FROM cb_i i ORDER BY i.id LIMIT o.n) AS t), \
            (SELECT SUM(g.v) FROM generate_series(1, o.n) AS g(v)) \
         FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(2), Value::Int64(3)],
            vec![Value::Int64(2), Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(0), Value::Null],
        ]
    );
}

#[test]
fn a_subquery_in_a_grouped_statement_reads_grouped_columns_only() {
    let e = engine();
    let err = execute_sql(
        &e,
        "SELECT o.n, (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) FROM cb_o o GROUP BY o.n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("GROUP BY"), "{err}");
    let rows = query_rows(
        &e,
        "SELECT o.id, (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) FROM cb_o o \
         GROUP BY o.id ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(0)],
        ]
    );
}

#[test]
fn a_join_condition_reads_the_outer_row() {
    let e = engine();
    let rows = query_rows(
        &e,
        "SELECT o.id, \
            (SELECT COUNT(*) FROM cb_i a JOIN cb_i b ON a.o = b.o AND a.o = o.id), \
            (SELECT COUNT(b.id) FROM cb_i a LEFT JOIN cb_i b ON b.id = a.id + o.id), \
            (SELECT COUNT(*) FROM cb_i a NATURAL JOIN cb_i b \
                LEFT SEMI JOIN cb_i c ON c.o = o.id AND c.id >= a.id) \
         FROM cb_o o ORDER BY o.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(4),
                Value::Int64(1),
                Value::Int64(2)
            ],
            vec![
                Value::Int64(2),
                Value::Int64(1),
                Value::Int64(0),
                Value::Int64(3)
            ],
            vec![
                Value::Int64(3),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0)
            ],
        ]
    );
}

#[test]
fn sibling_subqueries_under_an_operator_keep_their_own_rows() {
    let e = engine();
    let i = Value::Int64;
    assert_eq!(
        query_rows(
            &e,
            "SELECT o.id, (SELECT SUM(id) FROM cb_i i WHERE i.o = o.id) + 0, \
             (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) + 0 FROM cb_o o ORDER BY o.id",
        ),
        vec![
            vec![i(1), i(21), i(2)],
            vec![i(2), i(20), i(1)],
            vec![i(3), Value::Null, i(0)],
        ]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT o.id, (SELECT MAX(id) FROM cb_i i WHERE i.o = o.id) + 0, \
             (SELECT MIN(id) FROM cb_i i WHERE i.o = o.id) + 0 FROM cb_o o \
             WHERE (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) > 0 ORDER BY o.id",
        ),
        vec![vec![i(1), i(11), i(10)], vec![i(2), i(20), i(20)]]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT (SELECT 'a' FROM cb_i i WHERE i.id = o.id + 9) || '', \
             (SELECT 'b' FROM cb_i i WHERE i.id = o.id + 9) || '' FROM cb_o o WHERE o.id = 1",
        ),
        vec![vec![Value::text("a"), Value::text("b")]]
    );
}

/// What a correlated subquery builds while it runs (its output rows, groups, `DISTINCT` keys,
/// a join that reads the outer row) is charged as it is made, so a small pool stops it.
#[test]
fn correlated_subquery_work_is_charged_to_the_pool() {
    let e = Engine::create(Arc::new(SimVfs::new(0x6d1)), EngineConfig::default()).expect("ok");
    execute_sql(&e, "CREATE TABLE cm (id INT PRIMARY KEY, g INT, s TEXT)").expect("ok");
    let values: Vec<String> = (1..=300)
        .map(|i| format!("({i}, {}, 'x{i}')", i % 7))
        .collect();
    execute_sql(&e, &format!("INSERT INTO cm VALUES {}", values.join(", "))).expect("ok");
    // Chunked wide projection + spilling GROUP BY runs `REPEAT(b.s, 2000)` within a 1 MiB pool.
    {
        let pool = rizzdb_query::QueryMemoryPool::new(1024 * 1024);
        let st = pool.statement();
        let res = rizzdb_query::execute_sql_with(
            &e,
            "SELECT a.id FROM cm a WHERE a.id < 3 AND EXISTS \
             (SELECT 1 FROM cm b WHERE b.g <> a.g GROUP BY REPEAT(b.s, 2000) HAVING COUNT(*) > 5)",
            &st,
        )
        .expect("chunked spilling correlated GROUP BY should succeed within 1 MiB pool");
        assert!(matches!(res, rizzdb_query::SqlResult::Query(rs) if rs.row_count() == 0));
        drop(st);
        assert_eq!(pool.used(), 0);
    }
    for (budget, sql) in [
        (
            1024 * 1024,
            "SELECT a.id FROM cm a WHERE a.id < 3 AND 'zz' IN \
             (SELECT REPEAT(b.s, 2000) FROM cm b WHERE b.g <> a.g)",
        ),
        (
            256 * 1024,
            "SELECT a.id FROM cm a WHERE a.id < 3 AND EXISTS \
             (SELECT 1 FROM cm b WHERE b.g <> a.g GROUP BY REPEAT(b.s, 120000) HAVING COUNT(*) > 5)",
        ),
    ] {
        let pool = rizzdb_query::QueryMemoryPool::new(budget);
        let err = {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(&e, sql, &st)
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{sql}: {err:?}"
        );
        assert_eq!(pool.used(), 0, "{sql}");
    }
    // `EXISTS` takes the first row, so its `DISTINCT` keeps none; and a join whose side the
    // filter empties builds nothing: both run within the pool.
    for (sql, rows) in [
        (
            "SELECT a.id FROM cm a WHERE a.id < 3 AND EXISTS \
             (SELECT DISTINCT REPEAT(b.s, 2000) FROM cm b WHERE b.g <> a.g)",
            2,
        ),
        (
            "SELECT a.id FROM cm a WHERE a.id = 1 AND EXISTS \
             (SELECT 1 FROM cm b JOIN cm c ON c.id > b.id AND a.id > 0 \
              WHERE REPEAT(c.s, 50) = '')",
            0,
        ),
    ] {
        let pool = rizzdb_query::QueryMemoryPool::new(1024 * 1024);
        let SqlResult::Query(rs) = {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(&e, sql, &st)
        }
        .expect("ok") else {
            panic!("expected rows");
        };
        assert_eq!(rs.row_count(), rows, "{sql}");
        assert_eq!(pool.used(), 0, "{sql}");
    }
}

#[test]
fn a_subquery_under_case_and_or_runs_only_where_its_branch_is_taken() {
    // `(SELECT i.id FROM cb_i i WHERE i.o = o.id)` returns two rows for `o.id = 1`, an error
    // wherever it runs for that row.
    let e = engine();
    let sub = "(SELECT i.id FROM cb_i i WHERE i.o = o.id)";
    let cases = [
        (
            format!(
                "SELECT o.id, CASE WHEN o.id = 2 THEN {sub} ELSE -1 END FROM cb_o o ORDER BY o.id"
            ),
            vec![
                (1, Value::Int64(-1)),
                (2, Value::Int64(20)),
                (3, Value::Int64(-1)),
            ],
        ),
        (
            format!(
                "SELECT o.id, CASE WHEN o.id = 1 THEN -1 WHEN o.n > 0 THEN {sub} END \
                 FROM cb_o o ORDER BY o.id"
            ),
            vec![
                (1, Value::Int64(-1)),
                (2, Value::Int64(20)),
                (3, Value::Null),
            ],
        ),
        (
            format!("SELECT o.id, o.id <> 1 AND {sub} = 20 FROM cb_o o ORDER BY o.id"),
            vec![
                (1, Value::Bool(false)),
                (2, Value::Bool(true)),
                (3, Value::Null),
            ],
        ),
        (
            format!("SELECT o.id, o.id = 1 OR {sub} = 20 FROM cb_o o ORDER BY o.id"),
            vec![
                (1, Value::Bool(true)),
                (2, Value::Bool(true)),
                (3, Value::Null),
            ],
        ),
        (
            format!("SELECT o.id, 0 FROM cb_o o WHERE o.id = 1 OR {sub} = 20 ORDER BY o.id"),
            vec![(1, Value::Int32(0)), (2, Value::Int32(0))],
        ),
    ];
    for (sql, want) in cases {
        let want: Vec<Vec<Value>> = want
            .into_iter()
            .map(|(id, v)| vec![Value::Int64(id), v])
            .collect();
        assert_eq!(query_rows(&e, &sql), want, "{sql}");
    }
}

#[test]
fn a_correlated_in_and_a_subquery_in_an_aggregate_argument_read_each_row() {
    let e = engine();
    let cases = [
        (
            "SELECT o.id, o.n IN (SELECT i.o FROM cb_i i WHERE i.o <= o.id) FROM cb_o o \
             ORDER BY o.id",
            vec![
                vec![Value::Int64(1), Value::Bool(false)],
                vec![Value::Int64(2), Value::Bool(true)],
                vec![Value::Int64(3), Value::Bool(false)],
            ],
        ),
        (
            "SELECT o.id, o.n NOT IN (SELECT i.o FROM cb_i i WHERE i.o <= o.id) FROM cb_o o \
             ORDER BY o.id",
            vec![
                vec![Value::Int64(1), Value::Bool(true)],
                vec![Value::Int64(2), Value::Bool(false)],
                vec![Value::Int64(3), Value::Bool(true)],
            ],
        ),
        (
            "SELECT SUM((SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id)) FROM cb_o o",
            vec![vec![Value::Int64(3)]],
        ),
        (
            "SELECT o.n > 0, STRING_AGG(DISTINCT CAST((SELECT MAX(i.id) FROM cb_i i \
             WHERE i.o = o.id) AS TEXT), ',') FROM cb_o o GROUP BY o.n > 0 ORDER BY 1",
            vec![
                vec![Value::Bool(false), Value::Null],
                vec![Value::Bool(true), Value::text("11,20")],
            ],
        ),
    ];
    for (sql, want) in cases {
        assert_eq!(query_rows(&e, sql), want, "{sql}");
    }
}

#[test]
fn a_union_arm_with_a_correlated_subquery_runs_per_row_of_its_arm() {
    let e = engine();
    let sql = "SELECT o.id, (SELECT COUNT(*) FROM cb_i i WHERE i.o = o.id) FROM cb_o o \
               UNION ALL SELECT o.id + 10, CASE WHEN o.id = 2 THEN \
               (SELECT i.id FROM cb_i i WHERE i.o = o.id) ELSE -1 END FROM cb_o o \
               ORDER BY 1";
    let rows: Vec<(i64, i64)> = vec![(1, 2), (2, 1), (3, 0), (11, -1), (12, 20), (13, -1)];
    let want: Vec<Vec<Value>> = rows
        .into_iter()
        .map(|(a, b)| vec![Value::Int64(a), Value::Int64(b)])
        .collect();
    assert_eq!(query_rows(&e, sql), want);
}

#[test]
fn a_joined_table_function_reads_the_outer_row() {
    let e = engine();
    let sql = "SELECT o.id, (SELECT g.v FROM cb_i i, generate_series(1, o.n) AS g(v) \
               WHERE i.o = o.id ORDER BY g.v DESC LIMIT 1) FROM cb_o o ORDER BY o.id";
    assert_eq!(
        query_rows(&e, sql),
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(1)],
            vec![Value::Int64(3), Value::Null],
        ]
    );
}

#[test]
fn nested_in_subquery_with_uncorrelated_in_and_correlated_scalar_agg() {
    let e = engine();
    for sql in [
        "CREATE TABLE q20_nation (n_nationkey INT PRIMARY KEY, n_name TEXT)",
        "CREATE TABLE q20_supplier (s_suppkey INT PRIMARY KEY, s_name TEXT, s_nationkey INT)",
        "CREATE TABLE q20_part (p_partkey INT PRIMARY KEY, p_name TEXT)",
        "CREATE TABLE q20_partsupp (ps_partkey INT, ps_suppkey INT, ps_availqty INT, PRIMARY KEY (ps_partkey, ps_suppkey))",
        "CREATE TABLE q20_lineitem (l_id INT PRIMARY KEY, l_partkey INT, l_suppkey INT, l_quantity INT)",
        "INSERT INTO q20_nation VALUES (1, 'USA'), (2, 'JAPAN')",
        "INSERT INTO q20_supplier VALUES (1, 'Sup#1', 1), (2, 'Sup#2', 2), (3, 'Sup#3', 1)",
        "INSERT INTO q20_part VALUES (10, 'green widget'), (20, 'blue widget')",
        "INSERT INTO q20_partsupp VALUES (10, 1, 50), (10, 2, 40), (10, 3, 5), (20, 3, 99)",
        "INSERT INTO q20_lineitem VALUES (1, 10, 1, 40), (2, 10, 2, 30), (3, 10, 3, 20)",
    ] {
        execute_sql(&e, sql).expect("setup ok");
    }
    let rows = query_rows(
        &e,
        "SELECT s.s_name, n.n_name \
         FROM q20_supplier s \
         INNER JOIN q20_nation n ON s.s_nationkey = n.n_nationkey \
         WHERE s.s_suppkey IN ( \
             SELECT ps.ps_suppkey \
             FROM q20_partsupp ps \
             WHERE ps.ps_partkey IN ( \
                 SELECT p.p_partkey FROM q20_part p WHERE p.p_name LIKE 'green%' \
             ) \
             AND ps.ps_availqty > ( \
                 SELECT 0.5 * SUM(l.l_quantity) \
                 FROM q20_lineitem l \
                 WHERE l.l_partkey = ps.ps_partkey AND l.l_suppkey = ps.ps_suppkey \
             ) \
         ) \
         ORDER BY s.s_name",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::text("Sup#1"), Value::text("USA")],
            vec![Value::text("Sup#2"), Value::text("JAPAN")],
        ]
    );
}

#[test]
fn correlated_table_func_params_group_by_and_memo_soft_budget() {
    let e = Engine::create(Arc::new(SimVfs::new(0x6d2)), EngineConfig::default()).expect("ok");
    execute_sql(
        &e,
        "CREATE TABLE tf_t (id INT PRIMARY KEY, n INT, pad TEXT)",
    )
    .expect("ok");
    execute_sql(
        &e,
        "INSERT INTO tf_t VALUES (4, 1, 'a'), (5, 3, 'b'), (6, 3, 'c')",
    )
    .expect("ok");

    // 1. User `$1` inside correlated `TableFunc::args` must not collide with rewritten outer ref.
    let prep = rizzdb_query::prepare_sql(
        "SELECT s.id FROM tf_t s WHERE EXISTS (SELECT 1 FROM generate_series($1, s.n)) ORDER BY s.id",
    )
    .expect("prepare");
    let SqlResult::Query(rs) = prep.execute(&e, &[Value::Int64(2)]).expect("exec") else {
        panic!("expected query result");
    };
    let rows: Vec<Vec<Value>> = rs.rows().map(|r| r.to_vec()).collect();
    assert_eq!(
        rows,
        vec![vec![Value::Int32(5)], vec![Value::Int32(6)]],
        "user $1 in correlated TableFunc::args must not be overwritten by outer ref"
    );

    // 2. `GROUP BY` + `HAVING EXISTS (... FROM generate_series(1, s.n))` must carry and remap
    // outer columns referenced in `TableFunc::args` without OOB panic or wrong slot reads.
    assert_eq!(
        query_rows(
            &e,
            "SELECT s.n FROM tf_t s GROUP BY s.n \
             HAVING EXISTS (SELECT 1 FROM generate_series(2, s.n)) ORDER BY s.n",
        ),
        vec![vec![Value::Int32(3)]]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT s.n, COUNT(*) FROM tf_t s GROUP BY s.n \
             HAVING EXISTS (SELECT 1 FROM generate_series(2, s.n)) ORDER BY s.n",
        ),
        vec![vec![Value::Int32(3), Value::Int64(2)]]
    );

    // 3. Optional memoization in `Correlated::eval_row` must degrade gracefully under a tight
    // `QueryMemoryPool` instead of failing a streaming query with `MemoryBudgetExceeded`.
    execute_sql(&e, "CREATE TABLE memo_o (id INT PRIMARY KEY, k TEXT)").expect("ok");
    execute_sql(&e, "CREATE TABLE memo_i (id INT PRIMARY KEY, k TEXT)").expect("ok");
    let vals: Vec<String> = (1..=300)
        .map(|k| format!("({k}, '{k:04}-{}')", "p".repeat(120)))
        .collect();
    execute_sql(
        &e,
        &format!("INSERT INTO memo_o VALUES {}", vals.join(", ")),
    )
    .expect("ok");
    execute_sql(&e, "INSERT INTO memo_i VALUES (1, '0001-x')").expect("ok");
    let pool = rizzdb_query::QueryMemoryPool::new(64 * 1024);
    let st = Arc::new(rizzdb_query::Statement::new().metered(Some(&pool)));
    let prep = rizzdb_query::prepare_sql(
        "SELECT o.id FROM memo_o o \
         WHERE EXISTS (SELECT 1 FROM memo_i i WHERE i.k <= o.k AND o.k <> '')",
    )
    .expect("prepare");
    let ro = e.begin_read_only();
    let mut count = 0usize;
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let rizzdb_query::StreamItem::Batch(b) = item {
                count += b.len();
            }
            Ok(())
        })
    })
    .expect("streaming correlated Apply must not OOM on optional memo cache");
    drop(ro);
    assert!(count > 0);
    assert_eq!(pool.used(), 0);
}

fn run_metered_exec_subq_batch_bounds(mode: rizzdb_txn::RowStorage) {
    let e = Engine::create(
        Arc::new(SimVfs::new(0x6d3)),
        EngineConfig {
            row_storage: mode,
            ..Default::default()
        },
    )
    .expect("create engine");
    execute_sql(
        &e,
        "CREATE TABLE mb_o (id INT PRIMARY KEY, grp INT, pad TEXT)",
    )
    .expect("ok");
    execute_sql(
        &e,
        "CREATE TABLE mb_i (id INT PRIMARY KEY, grp INT, pad TEXT)",
    )
    .expect("ok");
    let wide_pad = "p".repeat(1200);
    let o_vals: Vec<String> = (1..=60)
        .map(|i| format!("({i}, {}, 'o{i:03}-{wide_pad}')", i % 4))
        .collect();
    let i_vals: Vec<String> = (1..=60)
        .map(|i| format!("({i}, {}, 'i{i:03}-{wide_pad}')", i % 4))
        .collect();
    execute_sql(
        &e,
        &format!("INSERT INTO mb_o VALUES {}", o_vals.join(", ")),
    )
    .expect("ok");
    execute_sql(
        &e,
        &format!("INSERT INTO mb_i VALUES {}", i_vals.join(", ")),
    )
    .expect("ok");

    // 1. Wide-value correlated Apply must split emitted batches via MeteredBatchBuilder and stay
    //    within a tight QueryMemoryPool while streaming, and reject an oversized single row.
    let tight = rizzdb_query::QueryMemoryPool::new(160 * 1024);
    let st = Arc::new(
        rizzdb_query::Statement::new()
            .metered(Some(&tight))
            .without_free_allowance(),
    );
    let apply_sql = "SELECT o.id, (SELECT repeat('x', 40000) FROM mb_i i WHERE i.id = o.id LIMIT 1) \
                     FROM mb_o o";
    let prep_apply = rizzdb_query::prepare_sql(apply_sql).expect("prepare apply");
    let ro = e.begin_read_only();
    let mut rows = 0usize;
    let mut batches = 0usize;
    let mut max_batch_rows = 0usize;
    st.run(&ro, || {
        prep_apply.stream_query(&ro, &[], |item| {
            if let rizzdb_query::StreamItem::Batch(b) = item {
                rows += b.len();
                batches += 1;
                max_batch_rows = max_batch_rows.max(b.len());
            }
            Ok(())
        })
    })
    .expect("streaming wide correlated Apply must split batches within pool");
    drop(ro);
    assert_eq!(rows, 60);
    assert!(
        batches >= 10 && max_batch_rows <= 6,
        "wide correlated Apply must split batches instead of buffering full input (batches={batches}, max_batch_rows={max_batch_rows})"
    );
    assert_eq!(tight.used(), 0);

    // Oversized single scalar subquery row (both table-backed and FROM-less) must fail with
    // MemoryBudgetExceeded instead of bypassing QueryMemoryPool.
    let tiny = rizzdb_query::QueryMemoryPool::new(64 * 1024);
    for oversized_sql in [
        "SELECT o.id, (SELECT repeat('x', 200000) FROM mb_i i WHERE i.id = o.id LIMIT 1) \
         FROM mb_o o WHERE o.id = 1",
        "SELECT (SELECT repeat('x', 200000))",
    ] {
        let st_tiny = Arc::new(
            rizzdb_query::Statement::new()
                .metered(Some(&tiny))
                .without_free_allowance(),
        );
        let prep = rizzdb_query::prepare_sql(oversized_sql).expect("prepare oversized");
        let ro = e.begin_read_only();
        let err = st_tiny
            .run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())))
            .expect_err("oversized correlated Apply row must fail under tight QueryMemoryPool");
        drop(ro);
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{oversized_sql}: expected MemoryBudgetExceeded, got {err:?}"
        );
        assert_eq!(tiny.used(), 0, "{oversized_sql}");
    }

    // 2. Memo-hit loop in Apply::run must observe per-row cooperative cancellation.
    let cancel_pool = rizzdb_query::QueryMemoryPool::new(512 * 1024);
    let st_cancel = Arc::new(
        rizzdb_query::Statement::new()
            .metered(Some(&cancel_pool))
            .with_cancel_on_index(20),
    );
    let prep_memo = rizzdb_query::prepare_sql(
        "SELECT o.id, (SELECT COUNT(*) FROM mb_i i WHERE i.grp = o.grp) FROM mb_o o",
    )
    .expect("prepare memo cancel");
    let ro = e.begin_read_only();
    let cancel_err = st_cancel
        .run(&ro, || prep_memo.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("Apply::run must cancel cooperatively on memo-hit rows");
    drop(ro);
    assert!(
        matches!(cancel_err, rizzdb_core::Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {cancel_err:?}"
    );
    assert_eq!(cancel_pool.used(), 0);

    // 3. CorrelatedLeftJoin must emit wide batches via MeteredBatchBuilder and respect tight pools.
    let clj_sql = "SELECT l.id, r.pad FROM mb_o l LEFT JOIN mb_i r \
                   ON l.id = r.id AND EXISTS (SELECT 1 FROM mb_o x WHERE x.id = l.id AND x.grp = r.grp) \
                   ORDER BY l.id";
    let expected_clj = query_rows(&e, clj_sql);
    let clj_pool = rizzdb_query::QueryMemoryPool::new(160 * 1024);
    let st_clj = Arc::new(
        rizzdb_query::Statement::new()
            .metered(Some(&clj_pool))
            .without_free_allowance(),
    );
    let prep_clj = rizzdb_query::prepare_sql(clj_sql).expect("prepare clj");
    let ro = e.begin_read_only();
    let mut got_clj: Vec<Vec<Value>> = Vec::new();
    st_clj
        .run(&ro, || {
            prep_clj.stream_query(&ro, &[], |item| {
                if let rizzdb_query::StreamItem::Batch(b) = item {
                    for r in 0..b.len() {
                        got_clj.push(b.columns().iter().map(|c| c.get(r)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("streaming CorrelatedLeftJoin must stay within pool");
    drop(ro);
    assert_eq!(got_clj, expected_clj);
    assert_eq!(clj_pool.used(), 0);

    // 4. Spilled materialized CTE + Window PartitionOut (InMem & Spilled) must match baseline
    //    and stream bounded batches with zero leaked reservations.
    execute_sql(
        &e,
        "CREATE TABLE mb_w (id INT PRIMARY KEY, grp INT, big TEXT)",
    )
    .expect("ok");
    let big_pad = "w".repeat(220);
    for chunk_start in (1..=2200).step_by(550) {
        let w_vals: Vec<String> = (chunk_start..(chunk_start + 550))
            .map(|i| format!("({i}, {}, '{big_pad}')", i % 4))
            .collect();
        execute_sql(
            &e,
            &format!("INSERT INTO mb_w VALUES {}", w_vals.join(", ")),
        )
        .expect("ok");
    }
    let win_cte_sql = "WITH m AS MATERIALIZED (SELECT id, grp, big FROM mb_w) \
                       SELECT id, length(big), COUNT(*) OVER (PARTITION BY grp) FROM m ORDER BY id";
    let expected_win = query_rows(&e, win_cte_sql);
    let win_pool = rizzdb_query::QueryMemoryPool::new(384 * 1024);
    let st_win = Arc::new(
        rizzdb_query::Statement::new()
            .metered(Some(&win_pool))
            .without_free_allowance(),
    );
    let prep_win = rizzdb_query::prepare_sql(win_cte_sql).expect("prepare win cte");
    let ro = e.begin_read_only();
    let mut got_win: Vec<Vec<Value>> = Vec::new();
    st_win
        .run(&ro, || {
            prep_win.stream_query(&ro, &[], |item| {
                if let rizzdb_query::StreamItem::Batch(b) = item {
                    for r in 0..b.len() {
                        got_win.push(b.columns().iter().map(|c| c.get(r)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("spilled CteSpool + Window PartitionOut must stream within pool");
    drop(ro);
    assert_eq!(got_win, expected_win);
    assert_eq!(win_pool.used(), 0);
}

#[test]
fn apply_correlated_left_join_window_and_cte_spool_meter_wide_batches_row() {
    run_metered_exec_subq_batch_bounds(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn apply_correlated_left_join_window_and_cte_spool_meter_wide_batches_column() {
    run_metered_exec_subq_batch_bounds(rizzdb_txn::RowStorage::Column);
}
