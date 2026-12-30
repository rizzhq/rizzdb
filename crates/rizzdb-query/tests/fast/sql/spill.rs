//! Spilling execution tests (`ADR-0080`): external merge sort, partitioned `DISTINCT` / `UNION`,
//! partitioned/sorted `HashAggregate`, and Grace hash join with recursive re-partitioning and
//! chunked block-nested-loop skew fallback.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{Error, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

/// Streams all rows of `sql` under `pool` using `PreparedSql::stream_query` (bounded memory even
/// when total output exceeds `pool`), returning `(rows, spill_bytes, spill_files)`.
fn stream_under_pool(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    sql: &str,
) -> (Vec<Vec<Value>>, u64, u64) {
    stream_under_pool_mode(engine, pool, sql, true)
}

fn stream_under_pool_strict(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    sql: &str,
) -> (Vec<Vec<Value>>, u64, u64) {
    stream_under_pool_mode(engine, pool, sql, false)
}

fn stream_under_pool_mode(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    sql: &str,
    use_free_allowance: bool,
) -> (Vec<Vec<Value>>, u64, u64) {
    let prep = prepare_sql(sql).unwrap_or_else(|e| panic!("prepare failed for {sql}: {e}"));
    let stmt = Statement::new().metered(Some(pool));
    let st = Arc::new(if use_free_allowance {
        stmt
    } else {
        stmt.without_free_allowance()
    });
    let ro = engine.begin_read_only();
    let mut rows = Vec::new();
    let (res, prof) = capture(|| {
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    for i in 0..batch.len() {
                        rows.push(batch.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
    });
    drop(ro);
    res.unwrap_or_else(|e| panic!("stream failed for {sql}: {e}"));
    assert_eq!(pool.used(), 0, "pool leaked bytes on {sql}");
    (
        rows,
        prof.counter(Counter::SpillBytes),
        prof.counter(Counter::SpillFiles),
    )
}

fn insert_chunked(engine: &Engine, table: &str, vals: &[String]) {
    for chunk in vals.chunks(1000) {
        execute_sql(
            engine,
            &format!("INSERT INTO {table} VALUES {}", chunk.join(", ")),
        )
        .expect("chunked insert");
    }
}

fn assert_no_query_spill_files(vfs: &SimVfs, label: &str) {
    let leftover: Vec<String> = vfs
        .list()
        .expect("vfs list")
        .into_iter()
        .filter(|n| rizzdb_log::checkpoint::is_query_spill_name(n))
        .collect();
    assert!(
        leftover.is_empty(),
        "{label}: leftover query spill files on VFS: {leftover:?}"
    );
}

fn sort_rows_canonical(rows: &mut [Vec<Value>]) {
    rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
}

fn setup_docs(seed: u64) -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE docs (id INT PRIMARY KEY, k INT, body TEXT NOT NULL)",
    )
    .expect("create docs");
    let pad = "d".repeat(72);
    let mut vals = Vec::with_capacity(6000);
    // 6,000 rows with 3,000 distinct `(k, body)` pairs (~680 KiB unique keys > 256 KiB free + 256 KiB pool).
    for i in 0..6000_i64 {
        let key = i % 3000;
        let k_sql = if key == 0 {
            "NULL".to_owned()
        } else {
            key.to_string()
        };
        vals.push(format!("({i}, {k_sql}, 'body-{key:04}-{pad}')"));
    }
    insert_chunked(&engine, "docs", &vals);
    (vfs, engine)
}

fn setup_events(seed: u64) -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE events (id INT PRIMARY KEY, grp TEXT, val INT, amt DECIMAL(10, 2), tag TEXT NOT NULL)",
    )
    .expect("create events");
    let pad = "a".repeat(56);
    let mut vals = Vec::with_capacity(5000);
    // 5,000 rows across 2,500 distinct groups and 4,800 distinct tags (> 256 KiB free + 384 KiB pool).
    for i in 0..5000_i64 {
        let g = i % 2500;
        let grp_sql = if g == 0 {
            "NULL".to_owned()
        } else {
            format!("'grp-{g:04}-{pad}'")
        };
        let v = if i % 17 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 7) % 90).to_string()
        };
        let tag = format!("t{:04}-{pad}", i % 4800);
        vals.push(format!(
            "({i}, {grp_sql}, {v}, DECIMAL '{}.25', '{tag}')",
            (i % 40) + 1
        ));
    }
    insert_chunked(&engine, "events", &vals);
    (vfs, engine)
}

fn setup_join_tables(seed: u64, with_m: bool) -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    let tables: &[&str] = if with_m {
        &["l", "r", "m"]
    } else {
        &["l", "r"]
    };
    for tbl in tables {
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE {tbl} (id INT PRIMARY KEY, k INT, score INT, pad TEXT NOT NULL)"
            ),
        )
        .expect("create join table");
    }
    let pad = "j".repeat(64);
    let l_vals: Vec<String> = (0..1600_i64)
        .map(|i| {
            let k = if i % 25 == 0 {
                "NULL".to_owned()
            } else {
                (i % 900).to_string()
            };
            format!("({i}, {k}, {}, 'L-{i:04}-{pad}')", i % 10)
        })
        .collect();
    let r_vals: Vec<String> = (0..1600_i64)
        .map(|i| {
            let k = if i % 29 == 0 {
                "NULL".to_owned()
            } else {
                ((i + 40) % 950).to_string()
            };
            format!("({i}, {k}, {}, 'R-{i:04}-{pad}')", i % 10)
        })
        .collect();
    insert_chunked(&engine, "l", &l_vals);
    insert_chunked(&engine, "r", &r_vals);
    if with_m {
        let m_vals: Vec<String> = (0..1600_i64)
            .map(|i| format!("({i}, {}, {}, 'M-{i:04}-{pad}')", i % 850, i % 10))
            .collect();
        insert_chunked(&engine, "m", &m_vals);
    }
    (vfs, engine)
}

#[test]
fn sort_spills_multi_pass_matches_in_memory_and_cleans_up_files() {
    let vfs = Arc::new(SimVfs::new(4901));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, grp INT, score INT, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "p".repeat(64);
    let mut vals = Vec::with_capacity(6000);
    for i in 0..6000_i64 {
        let grp = if i % 19 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 37) % 17).to_string()
        };
        let score = if i % 23 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 13) % 50).to_string()
        };
        vals.push(format!("({i}, {grp}, {score}, '{i:04}-{pad}')"));
    }
    insert_chunked(&engine, "items", &vals);

    let pool = QueryMemoryPool::new(256 * 1024);
    for (sql, expect_spill) in [
        (
            "SELECT id, grp, score, pad FROM items ORDER BY grp ASC NULLS FIRST, score DESC NULLS LAST, id ASC",
            true,
        ),
        (
            "SELECT id, grp, pad FROM items ORDER BY score DESC NULLS FIRST, id DESC LIMIT 25 OFFSET 10",
            false,
        ),
        (
            "SELECT id, grp, pad FROM items ORDER BY score DESC NULLS FIRST, id DESC LIMIT 2000 OFFSET 2000",
            true,
        ),
    ] {
        let expected = query_rows(&engine, sql);
        let (got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
        assert_eq!(got, expected, "mismatch on {sql}");
        if expect_spill {
            assert!(
                spill_bytes > 0 && spill_files > 0,
                "expected sort to spill on {sql}: bytes={spill_bytes}, files={spill_files}"
            );
        } else {
            assert_eq!(
                (spill_bytes, spill_files),
                (0, 0),
                "expected bounded Top-N sort to stay in memory on {sql}"
            );
        }
        assert_no_query_spill_files(&vfs, sql);
    }
}

#[test]
fn top_n_mixed_direction_prefix_stop_and_shared_memory_manager_spill() {
    use rizzdb_core::{MemoryClass, MemoryManager};

    let vfs = Arc::new(SimVfs::new(4988));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE catalog (id BIGINT PRIMARY KEY, price BIGINT NOT NULL, score BIGINT, label TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_catalog_price ON catalog USING ORDERED (price, id)",
    )
    .unwrap();

    let pad = "x".repeat(80);
    let mut vals = Vec::with_capacity(4000);
    for i in 1..=4000_i64 {
        let price = ((i * 73) % 40) * 100; // heavy ties on boundary price
        let score = if i % 17 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 29) % 50).to_string()
        };
        vals.push(format!("({i}, {price}, {score}, 'item-{i:05}-{pad}')"));
    }
    insert_chunked(&engine, "catalog", &vals);

    // Confirm mixed-direction ORDER BY price DESC, id ASC LIMIT 24 uses the ordered index prefix.
    let explain = execute_sql(
        &engine,
        "EXPLAIN SELECT id, price, label FROM catalog ORDER BY price DESC, id ASC LIMIT 24",
    )
    .unwrap();
    let plan = match explain {
        rizzdb_query::SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        plan.contains("OrderedIndex idx_catalog_price"),
        "expected mixed-direction LIMIT query to use ordered index prefix stop, got:\n{plan}"
    );

    // Simulate a shared MemoryManager where resident secondary indexes consume most of
    // `total_budget`, leaving only ~384 KiB of headroom while Query's own share is larger.
    let total_budget = 2 * 1024 * 1024;
    let mgr = MemoryManager::new(total_budget);
    let held_indexes = 1664 * 1024;
    mgr.add_bytes(MemoryClass::Cache, held_indexes);
    assert_eq!(
        mgr.remaining(MemoryClass::Query),
        (total_budget - held_indexes).min(mgr.share(MemoryClass::Query))
    );

    let pool = QueryMemoryPool::with_manager(total_budget as usize, Arc::clone(&mgr));

    // 1. Mixed-direction indexed Top-N, unindexed Top-N, OFFSET, LIMIT 0/1, and NULL ordering all
    //    complete with zero spill bytes and match exact full results.
    for sql in [
        "SELECT id, price, label FROM catalog ORDER BY price DESC, id ASC LIMIT 24",
        "SELECT id, price, label FROM catalog ORDER BY price DESC, id ASC LIMIT 24 OFFSET 50",
        "SELECT id, price, label FROM catalog ORDER BY price DESC, id ASC LIMIT 0",
        "SELECT id, price, label FROM catalog ORDER BY price DESC, id ASC LIMIT 1",
        "SELECT id, score, label FROM catalog ORDER BY score DESC NULLS FIRST, id ASC LIMIT 24",
        "SELECT id, score, label FROM catalog ORDER BY score DESC NULLS LAST, id ASC LIMIT 24",
    ] {
        let expected = query_rows(&engine, sql);
        let (got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
        assert_eq!(got, expected, "mismatch on {sql}");
        assert_eq!(
            (spill_bytes, spill_files),
            (0, 0),
            "expected Top-N query to stay within heap without spilling: {sql}"
        );
        assert_no_query_spill_files(&vfs, sql);
    }

    // 2. Unbounded ORDER BY under the same tight shared MemoryManager spills cleanly to disk
    //    instead of failing with `53200: memory budget exceeded`.
    let unbounded = "SELECT id, score, label FROM catalog ORDER BY score DESC NULLS LAST, id ASC";
    let expected = query_rows(&engine, unbounded);
    let (got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, unbounded);
    assert_eq!(got, expected, "mismatch on unbounded spilled sort");
    assert!(
        spill_bytes > 0 && spill_files > 0,
        "expected unbounded sort under shared MemoryManager pressure to spill: bytes={spill_bytes}, files={spill_files}"
    );
    assert_no_query_spill_files(&vfs, unbounded);
    mgr.sub_bytes(MemoryClass::Cache, held_indexes);
}

#[test]
fn distinct_spills_and_cleans_up_on_early_limit() {
    let (vfs, engine) = setup_docs(4902);
    let pool = QueryMemoryPool::new(256 * 1024);

    let sql = "SELECT DISTINCT k, body FROM docs";
    let mut expected = query_rows(&engine, sql);
    let (mut got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
    sort_rows_canonical(&mut expected);
    sort_rows_canonical(&mut got);
    assert_eq!(got, expected);
    assert!(
        spill_bytes > 0 && spill_files > 0,
        "expected distinct to spill: bytes={spill_bytes}, files={spill_files}"
    );
    assert_no_query_spill_files(&vfs, sql);

    let (got_lim, spill_bytes, _) = stream_under_pool(
        &engine,
        &pool,
        "SELECT DISTINCT k, body FROM docs ORDER BY k ASC NULLS FIRST LIMIT 15",
    );
    assert_eq!(got_lim.len(), 15);
    assert!(spill_bytes > 0);
    assert_no_query_spill_files(&vfs, "distinct early limit");
}

#[test]
fn union_spills_with_trailing_union_all() {
    let (vfs, engine) = setup_docs(4903);
    let pool = QueryMemoryPool::new(256 * 1024);
    let sql = "SELECT k, body FROM docs WHERE id < 4000 \
               UNION SELECT k, body FROM docs WHERE id >= 2000 \
               UNION ALL SELECT k, body FROM docs WHERE id < 10";
    let mut expected = query_rows(&engine, sql);
    let (mut got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
    sort_rows_canonical(&mut expected);
    sort_rows_canonical(&mut got);
    assert_eq!(got, expected);
    assert!(
        spill_bytes > 0 && spill_files > 0,
        "expected union to spill: bytes={spill_bytes}, files={spill_files}"
    );
    assert_no_query_spill_files(&vfs, sql);
}

#[test]
fn aggregate_spills_columnar_and_streaming_output() {
    let (vfs, engine) = setup_events(4904);
    let pool = QueryMemoryPool::new(384 * 1024);
    let sql = "SELECT grp, COUNT(*), COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val), SUM(amt), AVG(amt) \
               FROM events GROUP BY grp";
    let mut expected = query_rows(&engine, sql);
    let (mut got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
    sort_rows_canonical(&mut expected);
    sort_rows_canonical(&mut got);
    assert_eq!(got, expected);
    assert!(
        spill_bytes > 0 && spill_files > 0,
        "expected grouped aggregate to spill: bytes={spill_bytes}, files={spill_files}"
    );
    assert_no_query_spill_files(&vfs, sql);
}

#[test]
fn aggregate_spills_distinct_string_agg_and_ungrouped() {
    let (vfs, engine) = setup_events(4905);
    let pool = QueryMemoryPool::new(384 * 1024);
    for sql in [
        "SELECT grp, COUNT(DISTINCT val), SUM(DISTINCT val), AVG(DISTINCT val), STRING_AGG(tag, ',') \
         FROM events GROUP BY grp",
        "SELECT COUNT(*), COUNT(DISTINCT tag), SUM(DISTINCT val), AVG(DISTINCT val) FROM events",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "mismatch on {sql}");
        assert!(
            spill_bytes > 0 && spill_files > 0,
            "expected aggregate to spill on {sql}: bytes={spill_bytes}, files={spill_files}"
        );
        assert_no_query_spill_files(&vfs, sql);
    }
}

#[test]
fn aggregate_spills_skewed_single_group_sorted_fallback() {
    let vfs = Arc::new(SimVfs::new(4906));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE skew_agg (id INT PRIMARY KEY, grp INT NOT NULL, tok TEXT NOT NULL)",
    )
    .unwrap();
    let skew_pad = "s".repeat(88);
    let skew_vals: Vec<String> = (0..5500_i64)
        .map(|i| format!("({i}, 1, 'tok-{:04}-{skew_pad}')", i % 4500))
        .collect();
    insert_chunked(&engine, "skew_agg", &skew_vals);

    let pool = QueryMemoryPool::new(384 * 1024);
    let sql = "SELECT grp, COUNT(*), COUNT(DISTINCT tok) FROM skew_agg GROUP BY grp";
    let expected = query_rows(&engine, sql);
    let (got, spill_bytes, _) = stream_under_pool(&engine, &pool, sql);
    assert_eq!(got, expected);
    assert!(spill_bytes > 0);
    assert_no_query_spill_files(&vfs, "skewed single-group aggregate");
}

#[test]
fn hash_join_spills_inner_and_left() {
    let (vfs, engine) = setup_join_tables(4907, false);
    let pool = QueryMemoryPool::new(128 * 1024);
    for sql in [
        "SELECT l.id, r.id, l.pad, r.pad FROM l INNER JOIN r ON l.k = r.k AND l.score <= r.score",
        "SELECT l.id, r.id, r.pad FROM l LEFT JOIN r ON l.k = r.k AND l.score = r.score",
        "SELECT l.id, r.id, r.pad FROM l RIGHT JOIN r ON l.k = r.k AND l.score = r.score",
        "SELECT l.id, r.id, l.pad, r.pad FROM l FULL OUTER JOIN r ON l.k = r.k AND l.score = r.score",
        "SELECT l.id, r.id, r.pad FROM l INNER JOIN r ON l.k = r.k + 1",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, spill_bytes, spill_files) = stream_under_pool_strict(&engine, &pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "mismatch on {sql}");
        assert!(
            spill_bytes > 0 && spill_files > 0,
            "expected hash join to spill on {sql}: bytes={spill_bytes}, files={spill_files}"
        );
        assert_no_query_spill_files(&vfs, sql);
    }
}

#[test]
fn hash_join_spills_semi_anti_and_three_way() {
    let (vfs, engine) = setup_join_tables(4908, true);
    let pool = QueryMemoryPool::new(128 * 1024);
    for sql in [
        "SELECT l.id, l.pad FROM l WHERE EXISTS (SELECT 1 FROM r WHERE r.k = l.k AND r.score >= l.score)",
        "SELECT l.id, l.pad FROM l WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = l.k AND r.score = l.score)",
        "SELECT l.id, r.id, m.id FROM l JOIN r ON l.k = r.k JOIN m ON r.k = m.k WHERE l.score = 3",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, spill_bytes, spill_files) = stream_under_pool_strict(&engine, &pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "mismatch on {sql}");
        assert!(
            spill_bytes > 0 && spill_files > 0,
            "expected hash join to spill on {sql}: bytes={spill_bytes}, files={spill_files}"
        );
        assert_no_query_spill_files(&vfs, sql);
    }
}

#[test]
fn hash_join_spills_skewed_single_key_bnl() {
    let vfs = Arc::new(SimVfs::new(4909));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    for tbl in ["sk_l", "sk_r"] {
        execute_sql(
            &engine,
            &format!("CREATE TABLE {tbl} (id INT PRIMARY KEY, k INT, v INT, pad TEXT NOT NULL)"),
        )
        .unwrap();
    }
    let pad = "j".repeat(64);
    let sk_l_vals: Vec<String> = (0..1600_i64)
        .map(|i| {
            let k = if i < 25 {
                "42".to_owned()
            } else if i < 35 {
                "99".to_owned()
            } else if i < 40 {
                "NULL".to_owned()
            } else {
                (1000 + i).to_string()
            };
            format!("({i}, {k}, {}, 'SL-{i:04}-{pad}')", i % 5)
        })
        .collect();
    let sk_r_vals: Vec<String> = (0..1600_i64)
        .map(|i| format!("({i}, 42, {}, 'SR-{i:04}-{pad}')", i % 7))
        .collect();
    insert_chunked(&engine, "sk_l", &sk_l_vals);
    insert_chunked(&engine, "sk_r", &sk_r_vals);

    let pool = QueryMemoryPool::new(128 * 1024);
    for sql in [
        "SELECT sk_l.id, sk_r.id, sk_l.pad, sk_r.pad FROM sk_l INNER JOIN sk_r ON sk_l.k = sk_r.k AND sk_l.v = sk_r.v WHERE sk_l.id < 40",
        "SELECT sk_l.id, sk_r.id, sk_r.pad FROM sk_l LEFT JOIN sk_r ON sk_l.k = sk_r.k AND sk_l.v = sk_r.v WHERE sk_l.id < 40",
        "SELECT sk_l.id, sk_r.id, sk_r.pad FROM (SELECT * FROM sk_l WHERE id < 40) sk_l RIGHT JOIN sk_r ON sk_l.k = sk_r.k AND sk_l.v = sk_r.v",
        "SELECT sk_l.id, sk_r.id, sk_r.pad FROM (SELECT * FROM sk_l WHERE id < 40) sk_l FULL OUTER JOIN sk_r ON sk_l.k = sk_r.k AND sk_l.v = sk_r.v",
        "SELECT sk_l.id, sk_l.pad FROM sk_l WHERE sk_l.id < 40 AND EXISTS (SELECT 1 FROM sk_r WHERE sk_r.k = sk_l.k AND sk_r.v = sk_l.v AND LENGTH(sk_r.pad) = LENGTH(sk_l.pad))",
        "SELECT sk_l.id, sk_l.pad FROM sk_l WHERE sk_l.id < 40 AND NOT EXISTS (SELECT 1 FROM sk_r WHERE sk_r.k = sk_l.k AND sk_r.v = sk_l.v AND LENGTH(sk_r.pad) = LENGTH(sk_l.pad))",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, spill_bytes, _) = stream_under_pool_strict(&engine, &pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "skewed join mismatch on {sql}");
        assert!(spill_bytes > 0, "expected skewed join to spill on {sql}");
        assert_no_query_spill_files(&vfs, sql);
    }
}

#[test]
fn spill_cleans_up_on_cancellation_and_recovery_sweeps_orphaned_query_spill_files() {
    let vfs = Arc::new(SimVfs::new(4910));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE big (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "c".repeat(72);
    let vals: Vec<String> = (0..5000_i64)
        .map(|i| format!("({i}, '{i:04}-{pad}')"))
        .collect();
    insert_chunked(&engine, "big", &vals);

    let pool = QueryMemoryPool::new(256 * 1024);
    let cancel = Arc::new(AtomicBool::new(false));
    let st = Arc::new(
        Statement::new()
            .metered(Some(&pool))
            .with_cancel_flag(cancel.clone()),
    );
    let prep = prepare_sql("SELECT id, pad FROM big ORDER BY pad DESC").unwrap();
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if matches!(item, StreamItem::Batch(_)) {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(())
            })
        })
        .unwrap_err();
    drop(ro);
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
    assert_eq!(pool.used(), 0);
    assert_no_query_spill_files(&vfs, "cancelled spilling sort");

    engine.checkpoint().unwrap();
    drop(engine);
    let orphan = "query-spill-0123456789abcdef-00000001.tmp";
    {
        let mut f = vfs.create(orphan).unwrap();
        f.append(b"orphaned-spill-data").unwrap();
        f.sync().unwrap();
    }
    assert!(vfs.list().unwrap().contains(&orphan.to_owned()));
    let reopened = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
    assert_no_query_spill_files(&vfs, "recovery sweep of orphaned query-spill file");
    drop(reopened);
}

#[test]
fn sparse_int_group_by_spills_when_finish_exceeds_budget() {
    let vfs = Arc::new(SimVfs::new(4911));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nums (id INT PRIMARY KEY, grp INT NOT NULL, amt INT NOT NULL)",
    )
    .unwrap();
    let vals: Vec<String> = (0..12_000_i64)
        .map(|i| format!("({i}, {}, {})", i % 6_000, (i * 13) % 1000))
        .collect();
    insert_chunked(&engine, "nums", &vals);

    let sql = "SELECT grp, COUNT(*), SUM(amt) FROM nums GROUP BY grp";
    let mut expected = query_rows(&engine, sql);
    sort_rows_canonical(&mut expected);

    let pool = QueryMemoryPool::new(512 * 1024);
    let (mut got, spill_bytes, spill_files) = stream_under_pool(&engine, &pool, sql);
    sort_rows_canonical(&mut got);
    assert_eq!(got, expected);
    assert!(
        spill_bytes > 0 && spill_files > 0,
        "expected sparse integer GROUP BY to spill (bytes={spill_bytes}, files={spill_files})"
    );
    assert_no_query_spill_files(&vfs, sql);
}

#[test]
fn wide_row_sort_and_join_stream_bounded_batches_under_tight_pool() {
    let vfs = Arc::new(SimVfs::new(4913));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE wide (id INT PRIMARY KEY, k INT NOT NULL, v TEXT NOT NULL)",
    )
    .unwrap();
    // 48 rows × 160 KiB ≈ 7.7 MiB: a single 4 MiB scan chunk fits under the 5 MiB pool while
    // the full table forces multi-run sort spill and Grace hash-join spill.
    let pad = "w".repeat(160 * 1024);
    let vals: Vec<String> = (0..48_i64)
        .map(|i| format!("({i}, {}, '{i:02}-{pad}')", i % 24))
        .collect();
    insert_chunked(&engine, "wide", &vals);

    let pool = QueryMemoryPool::new(5 * 1024 * 1024);

    // Spilled ORDER BY on wide text with LIMIT: output batches stay byte-capped and exact.
    let sort_sql = "SELECT id, length(v) FROM wide ORDER BY v DESC LIMIT 3";
    let expected_sort = query_rows(&engine, sort_sql);
    let (got_sort, sort_spill_bytes, sort_spill_files) =
        stream_under_pool(&engine, &pool, sort_sql);
    assert_eq!(got_sort, expected_sort);
    assert!(
        sort_spill_bytes > 0 && sort_spill_files > 0,
        "expected wide ORDER BY to spill (bytes={sort_spill_bytes}, files={sort_spill_files})"
    );
    assert_no_query_spill_files(&vfs, sort_sql);

    // Spilled Grace hash join on wide rows: both sides carry `v` so the build side always spills,
    // and streamed batches stay byte-capped by `OUT_BATCH_BYTES`.
    let join_sql = "SELECT a.id, b.id, a.v, b.v FROM wide a JOIN wide b ON a.k = b.k";
    let prep = prepare_sql(join_sql).unwrap();
    let st = Arc::new(Statement::new().metered(Some(&pool)));
    let ro = engine.begin_read_only();
    let mut got_pairs: Vec<(i64, i64, usize, usize)> = Vec::new();
    let mut max_batch_rows = 0usize;
    let (res, prof) = capture(|| {
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    max_batch_rows = max_batch_rows.max(batch.len());
                    for i in 0..batch.len() {
                        let Some(a_id) = batch.columns()[0].get(i).as_i64() else {
                            panic!("expected integer");
                        };
                        let Some(b_id) = batch.columns()[1].get(i).as_i64() else {
                            panic!("expected integer");
                        };
                        let Value::Text(a_v) = batch.columns()[2].get(i) else {
                            panic!("expected Text");
                        };
                        let Value::Text(b_v) = batch.columns()[3].get(i) else {
                            panic!("expected Text");
                        };
                        got_pairs.push((a_id, b_id, a_v.len(), b_v.len()));
                    }
                }
                Ok(())
            })
        })
    });
    drop(ro);
    res.unwrap();
    assert_eq!(pool.used(), 0);
    got_pairs.sort_unstable();
    let mut expected_pairs: Vec<(i64, i64, usize, usize)> = Vec::new();
    let expected_len = pad.len() + 3;
    for a in 0..48_i64 {
        for b in 0..48_i64 {
            if a % 24 == b % 24 {
                expected_pairs.push((a, b, expected_len, expected_len));
            }
        }
    }
    assert_eq!(got_pairs, expected_pairs);
    assert!(
        prof.counter(Counter::SpillBytes) > 0 && prof.counter(Counter::SpillFiles) > 0,
        "expected wide JOIN to spill"
    );
    assert!(
        max_batch_rows <= 4,
        "expected byte-capped wide-row join output batches, got batch of {max_batch_rows} rows"
    );
    assert_no_query_spill_files(&vfs, join_sql);
}

#[test]
fn recursive_cte_respects_memory_budget_and_cancellation() {
    let vfs = Arc::new(SimVfs::new(0x9ec7));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");

    // Large finite recursive CTE (UNION ALL and UNION) spills cleanly under a tight 64 KiB pool
    // and releases all reservations and spill files on completion.
    let pool = Arc::new(QueryMemoryPool::new(64 * 1024));
    let sql_all = "WITH RECURSIVE r(n, pad) AS (\
        SELECT 1, repeat('x', 80) \
        UNION ALL \
        SELECT n + 1, pad FROM r WHERE n < 1200\
    ) SELECT COUNT(*), SUM(n) FROM r";
    let (rows, spill_bytes, _) = stream_under_pool(&engine, &pool, sql_all);
    assert_eq!(rows, vec![vec![Value::Int64(1200), Value::Int64(720_600)]]);
    assert!(
        spill_bytes > 0,
        "expected recursive CTE UNION ALL to spill under 64 KiB pool"
    );
    assert_no_query_spill_files(&vfs, "recursive_cte_union_all");

    let sql_distinct = "WITH RECURSIVE r(n, pad) AS (\
        SELECT 1, repeat('y', 80) \
        UNION \
        SELECT CASE WHEN n < 900 THEN n + 1 ELSE 1 END, pad FROM r\
    ) SELECT COUNT(*), SUM(n) FROM r";
    let (rows_d, spill_bytes_d, _) = stream_under_pool(&engine, &pool, sql_distinct);
    assert_eq!(rows_d, vec![vec![Value::Int64(900), Value::Int64(405_450)]]);
    assert!(
        spill_bytes_d > 0,
        "expected recursive CTE UNION (distinct) to spill under 64 KiB pool"
    );
    assert_no_query_spill_files(&vfs, "recursive_cte_union_distinct");

    // Pre-cancelled statement aborts immediately inside the fixpoint loop.
    let prep = prepare_sql(
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT COUNT(*) FROM r",
    )
    .unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    let st_cancel = Arc::new(Statement::new().with_cancel_flag(cancel));
    let ro = engine.begin_read_only();
    let err = st_cancel
        .run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("cancelled recursive CTE should abort");
    drop(ro);
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
    assert_no_query_spill_files(&vfs, "recursive_cte_cancel");
}

#[test]
fn window_operator_respects_memory_budget_and_cancellation() {
    let vfs = Arc::new(SimVfs::new(0x71ad));
    let engine = Engine::create(vfs, EngineConfig::default()).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE win_mem (id INT PRIMARY KEY, grp INT, payload TEXT NOT NULL)",
    )
    .expect("create win_mem");
    let pad = "w".repeat(120);
    let vals: Vec<String> = (0..3000_i64)
        .map(|i| format!("({i}, {}, 'row-{i:04}-{pad}')", i % 10))
        .collect();
    insert_chunked(&engine, "win_mem", &vals);

    let prep = prepare_sql(
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY id), SUM(id) OVER (PARTITION BY grp) FROM win_mem",
    )
    .unwrap();

    // 64 KiB tight pool spills cleanly across all 3,000 rows without leaking reservations.
    let spill_pool = Arc::new(QueryMemoryPool::new(64 * 1024));
    let (spilled_rows, spill_bytes, _) = stream_under_pool(
        &engine,
        &spill_pool,
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY id), SUM(id) OVER (PARTITION BY grp) FROM win_mem",
    );
    assert_eq!(spilled_rows.len(), 3000);
    assert!(
        spill_bytes > 0,
        "expected 3000-row window operator to spill under 64 KiB pool"
    );
    assert_eq!(spill_pool.used(), 0, "window operator leaked memory");

    // Impossibly tight 256-byte pool rejects cleanly without leaking reservations.
    let tiny_pool = Arc::new(QueryMemoryPool::new(256));
    let st = Arc::new(Statement::new().metered(Some(&tiny_pool)));
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("window operator under 256 B budget must fail with MemoryBudgetExceeded");
    drop(ro);
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert_eq!(tiny_pool.used(), 0, "window operator leaked memory");

    // Pre-cancelled statement aborts cooperatively.
    let cancel = Arc::new(AtomicBool::new(true));
    let st_cancel = Arc::new(Statement::new().with_cancel_flag(cancel));
    let ro = engine.begin_read_only();
    let err = st_cancel
        .run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("cancelled window query should abort");
    drop(ro);
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );

    // Sufficient budget succeeds cleanly and releases all reservations.
    let ok_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));
    let (rows, _, _) = stream_under_pool(
        &engine,
        &ok_pool,
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY id) FROM win_mem ORDER BY id LIMIT 5",
    );
    assert_eq!(rows.len(), 5);
    assert_eq!(ok_pool.used(), 0);
}

#[test]
fn volatile_aggregate_spill_and_overflow_evaluate_nextval_once() {
    use rizzdb_query::SqlResult;

    let vfs = Arc::new(SimVfs::new(4921));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t_vol (id INT PRIMARY KEY, grp INT NOT NULL)",
    )
    .unwrap();
    let vals: Vec<String> = (1..=400_i64)
        .map(|i| format!("({i}, {})", i % 100))
        .collect();
    insert_chunked(&engine, "t_vol", &vals);
    execute_sql(&engine, "CREATE SEQUENCE seq_vol_spill").unwrap();
    execute_sql(&engine, "CREATE SEQUENCE seq_vol_ovf").unwrap();

    // 1. Grouped aggregate under a metered tight pool: must spill cleanly and invoke nextval()
    //    EXACTLY ONCE per input row (400 times, sum = 400*401/2 = 80200).
    let pool = Arc::new(QueryMemoryPool::new(256 * 1024));
    let st = Arc::new(Statement::new().metered(Some(&pool)));
    let mut tx = engine.begin();
    let res = {
        let _g = st.enter(&tx).unwrap();
        rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "SELECT grp, SUM(nextval('seq_vol_spill')) FROM t_vol GROUP BY grp",
        )
        .unwrap()
    };
    let SqlResult::Query(rs) = res else {
        panic!("expected query result");
    };
    assert_eq!(rs.row_count(), 100);
    let total_sum: i128 = rs
        .rows()
        .map(|r| match r.get(1) {
            Value::Int64(v) => i128::from(v),
            Value::Decimal(d) => d.units() / 10_i128.pow(u32::from(d.scale())),
            other => panic!("unexpected sum value {other:?}"),
        })
        .sum();
    assert_eq!(
        total_sum,
        400 * 401 / 2,
        "volatile aggregate sum mismatch (double evaluation?)"
    );
    let SqlResult::Query(nv) =
        rizzdb_query::execute_sql_in_txn(&mut tx, "SELECT nextval('seq_vol_spill')").unwrap()
    else {
        panic!("expected nextval query");
    };
    assert_eq!(
        nv.rows().next().unwrap().get(0),
        Value::Int64(401),
        "expected sequence to advance exactly 400 times during spilled aggregate"
    );
    tx.commit().unwrap();
    assert_eq!(pool.used(), 0);
    assert_no_query_spill_files(&vfs, "volatile aggregate spill");

    // 2. Ungrouped aggregate whose SUM overflows i64 (would previously trigger kernel Overflow
    //    fallback and re-scan nextval()): must fail with NumericOverflow after ONE pass (never
    //    advancing seq_vol_ovf twice).
    execute_sql(&engine, "CREATE TABLE t_ovf (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO t_ovf VALUES (1), (2), (3), (4)").unwrap();
    let mut tx = engine.begin();
    let err = rizzdb_query::execute_sql_in_txn(
        &mut tx,
        "SELECT SUM(nextval('seq_vol_ovf') + 5000000000000000000) FROM t_ovf",
    )
    .expect_err("i64 sum overflow should return NumericOverflow");
    assert!(matches!(err, Error::NumericOverflow), "got {err:?}");
    let SqlResult::Query(nv) =
        rizzdb_query::execute_sql_in_txn(&mut tx, "SELECT nextval('seq_vol_ovf')").unwrap()
    else {
        panic!("expected nextval query");
    };
    assert_eq!(
        nv.rows().next().unwrap().get(0),
        Value::Int64(5),
        "expected sequence to advance exactly 4 times during overflowing aggregate (no re-scan)"
    );
    tx.commit().unwrap();
}

#[test]
fn sorted_select_for_update_enforces_query_memory_pool_and_exists_srf_norec_and_array_pos() {
    use rizzdb_query::SqlResult;

    let vfs = Arc::new(SimVfs::new(4922));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. Sorted SELECT ... FOR UPDATE must charge materialized output rows to QueryMemoryPool.
    execute_sql(
        &engine,
        "CREATE TABLE lock_mem (id INT PRIMARY KEY, payload TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "x".repeat(256);
    let vals: Vec<String> = (0..1500_i64)
        .map(|i| format!("({i}, 'row-{i:04}-{pad}')"))
        .collect();
    insert_chunked(&engine, "lock_mem", &vals);

    let tight_pool = Arc::new(QueryMemoryPool::new(64 * 1024));
    let st_tight = Arc::new(Statement::new().metered(Some(&tight_pool)));
    {
        let mut tx = engine.begin();
        let err = {
            let _g = st_tight.enter(&tx).unwrap();
            rizzdb_query::execute_sql_in_txn(
                &mut tx,
                "SELECT id, payload FROM lock_mem ORDER BY id DESC FOR UPDATE",
            )
            .expect_err("sorted FOR UPDATE over 1500 wide rows must hit 64 KiB QueryMemoryPool")
        };
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
    }
    assert_eq!(tight_pool.used(), 0, "sorted FOR UPDATE leaked pool bytes");

    let ok_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));
    let st_ok = Arc::new(Statement::new().metered(Some(&ok_pool)));
    {
        let mut tx = engine.begin();
        let res = {
            let _g = st_ok.enter(&tx).unwrap();
            rizzdb_query::execute_sql_in_txn(
                &mut tx,
                "SELECT id, payload FROM lock_mem ORDER BY id DESC LIMIT 5 FOR UPDATE",
            )
            .unwrap()
        };
        let SqlResult::Query(rs) = res else {
            panic!("expected query result");
        };
        assert_eq!(rs.row_count(), 5);
        tx.commit().unwrap();
    }
    assert_eq!(
        ok_pool.used(),
        0,
        "sorted FOR UPDATE leaked pool bytes on ok path"
    );

    // 2. SQLancer NoREC oracle for correlated EXISTS / NOT EXISTS + target-list SRFs.
    execute_sql(
        &engine,
        "CREATE TABLE srf_outer (id INT PRIMARY KEY, n INT NOT NULL, arr INT[])",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO srf_outer VALUES (1, 0, '{}'), (2, 2, '{10,20}'), (3, 0, NULL), (4, 1, '{30}')",
    )
    .unwrap();
    for pred in [
        "EXISTS (SELECT unnest(s.arr))",
        "NOT EXISTS (SELECT unnest(s.arr))",
        "EXISTS (SELECT generate_series(1, s.n))",
        "NOT EXISTS (SELECT generate_series(1, s.n))",
    ] {
        let opt_cnt = query_rows(
            &engine,
            &format!("SELECT COUNT(*) FROM srf_outer s WHERE {pred}"),
        );
        let norec_cnt = query_rows(
            &engine,
            &format!("SELECT SUM(CASE WHEN {pred} THEN 1 ELSE 0 END) FROM srf_outer s"),
        );
        assert_eq!(opt_cnt, norec_cnt, "NoREC mismatch for `{pred}`");
    }

    // 3. ARRAY_POSITION checked bounds with i64::MAX / i64::MIN on negative lower bound.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT array_position('[-5:-4]={10,20}'::int4[], 20, 9223372036854775807)"
        ),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT array_position('[-5:-4]={10,20}'::int4[], 20, -9223372036854775808)"
        ),
        vec![vec![Value::Int32(-4)]]
    );
}

#[test]
fn single_huge_window_partition_spills_and_matches_in_memory() {
    let vfs = Arc::new(SimVfs::new(0x51a9));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE win_big (id INT PRIMARY KEY, v INT NOT NULL, pad TEXT NOT NULL)",
    )
    .expect("create win_big");
    let pad = "p".repeat(64);
    let vals: Vec<String> = (1..=6000_i64)
        .map(|i| format!("({i}, {}, '{pad}-{i:04}')", (i * 37) % 100))
        .collect();
    insert_chunked(&engine, "win_big", &vals);

    let sql = "SELECT id, \
        ROW_NUMBER() OVER (ORDER BY id), \
        SUM(v) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING), \
        MIN(v) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING), \
        MAX(v) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING), \
        LAG(v, 2, -1) OVER (ORDER BY id), \
        LEAD(v, 2, -1) OVER (ORDER BY id) \
        FROM win_big ORDER BY id";

    let expected = query_rows(&engine, sql);
    let tight_pool = QueryMemoryPool::new(256 * 1024);
    let (spilled, spill_bytes, _) = stream_under_pool(&engine, &tight_pool, sql);
    assert_eq!(
        spilled, expected,
        "spilled single-partition window mismatch"
    );
    assert!(
        spill_bytes > 0,
        "expected single huge window partition to spill under 256 KiB pool"
    );
    assert_no_query_spill_files(&vfs, "single_huge_window_partition");
}

#[test]
fn volatile_cte_evaluated_once_and_materialized_cte_spills() {
    let vfs = Arc::new(SimVfs::new(0xce7e));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    execute_sql(&engine, "CREATE SEQUENCE cte_seq START 1").unwrap();

    // Volatile CTE must NOT be inlined even when referenced twice or marked NOT MATERIALIZED.
    let rows = query_rows(
        &engine,
        "WITH v AS NOT MATERIALIZED (SELECT nextval('cte_seq') AS n) \
         SELECT a.n, b.n FROM v a, v b",
    );
    assert_eq!(rows, vec![vec![Value::Int64(1), Value::Int64(1)]]);

    // Multi-use materialized CTE spills cleanly under a tight 256 KiB pool and is scanned twice.
    execute_sql(
        &engine,
        "CREATE TABLE cte_big (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "c".repeat(64);
    let vals: Vec<String> = (1..=6000_i64)
        .map(|i| format!("({i}, '{pad}-{i:04}')"))
        .collect();
    insert_chunked(&engine, "cte_big", &vals);

    let sql = "WITH m AS MATERIALIZED (SELECT id, pad FROM cte_big) \
               SELECT (SELECT COUNT(*) FROM m), (SELECT SUM(id) FROM m)";
    let tight_pool = QueryMemoryPool::new(256 * 1024);
    let (res, spill_bytes, _) = stream_under_pool(&engine, &tight_pool, sql);
    assert_eq!(
        res,
        vec![vec![Value::Int64(6000), Value::Int64(18_003_000)]]
    );
    assert!(
        spill_bytes > 0,
        "expected materialized CTE to spill under 256 KiB pool"
    );
    assert_no_query_spill_files(&vfs, "materialized_cte_spill");
}

#[test]
fn intersect_and_except_spill_under_tight_memory() {
    let vfs = Arc::new(SimVfs::new(0x5e70));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE s_left (id INT PRIMARY KEY, k INT, pad TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s_right (id INT PRIMARY KEY, k INT, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "s".repeat(64);
    let lvals: Vec<String> = (0..5000_i64)
        .map(|i| format!("({i}, {}, '{pad}-{}')", i % 2000, i % 2000))
        .collect();
    let rvals: Vec<String> = (0..5000_i64)
        .map(|i| {
            format!(
                "({i}, {}, '{pad}-{}')",
                (i % 2000) + 1000,
                (i % 2000) + 1000
            )
        })
        .collect();
    insert_chunked(&engine, "s_left", &lvals);
    insert_chunked(&engine, "s_right", &rvals);

    let tight_pool = QueryMemoryPool::new(256 * 1024);
    for sql in [
        "SELECT k, pad FROM s_left INTERSECT SELECT k, pad FROM s_right ORDER BY k",
        "SELECT k, pad FROM s_left INTERSECT ALL SELECT k, pad FROM s_right ORDER BY k",
        "SELECT k, pad FROM s_left EXCEPT SELECT k, pad FROM s_right ORDER BY k",
        "SELECT k, pad FROM s_left EXCEPT ALL SELECT k, pad FROM s_right ORDER BY k",
    ] {
        let expected = query_rows(&engine, sql);
        let (spilled, spill_bytes, _) = stream_under_pool(&engine, &tight_pool, sql);
        assert_eq!(spilled, expected, "spilled set-op mismatch for `{sql}`");
        assert!(
            spill_bytes > 0,
            "expected `{sql}` to spill under 256 KiB pool"
        );
    }
    assert_no_query_spill_files(&vfs, "intersect_except_spill");
}

#[test]
fn window_empty_frames_decorrelate_metering_and_correlated_left_join_bounds() {
    let vfs = Arc::new(SimVfs::new(0x5a77));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");

    // 1. Sliding invertible SUM/COUNT after an empty frame (`None`) must recompute correctly.
    execute_sql(
        &engine,
        "CREATE TABLE win_empty (id INT PRIMARY KEY, s INT, e INT, v INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO win_empty VALUES \
         (0, 0, 5, 10), (1, 10, 10, 10), (2, 0, 3, 10), \
         (3, 0, 0, 10), (4, 0, 0, 10), (5, 0, 0, 10)",
    )
    .unwrap();
    let got = query_rows(
        &engine,
        "SELECT id, \
         SUM(v) OVER (ORDER BY id ROWS BETWEEN s FOLLOWING AND e FOLLOWING), \
         COUNT(v) OVER (ORDER BY id ROWS BETWEEN s FOLLOWING AND e FOLLOWING) \
         FROM win_empty ORDER BY id",
    );
    assert_eq!(
        got[0],
        vec![Value::Int32(0), Value::Int64(60), Value::Int64(6)]
    );
    assert_eq!(got[1], vec![Value::Int32(1), Value::Null, Value::Int64(0)]);
    assert_eq!(
        got[2],
        vec![Value::Int32(2), Value::Int64(40), Value::Int64(4)],
        "sliding invertible agg after empty frame must not drop rows 2..=5"
    );

    // 2. Spilled FIRST_VALUE / LAST_VALUE must return NULL on empty frames matching in-memory.
    execute_sql(
        &engine,
        "CREATE TABLE win_nav (id INT PRIMARY KEY, amt INT, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "n".repeat(120);
    let nav_vals: Vec<String> = (0..600_i64)
        .map(|i| format!("({i}, {}, '{pad}-{i:04}')", i * 10 + 7))
        .collect();
    insert_chunked(&engine, "win_nav", &nav_vals);
    let tight_pool = QueryMemoryPool::new(64 * 1024);
    for sql in [
        "SELECT id, FIRST_VALUE(amt) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 5 PRECEDING) FROM win_nav ORDER BY id",
        "SELECT id, LAST_VALUE(amt) OVER (ORDER BY id ROWS BETWEEN 5 FOLLOWING AND UNBOUNDED FOLLOWING) FROM win_nav ORDER BY id",
    ] {
        let expected = query_rows(&engine, sql);
        let (spilled, spill_bytes, _) = stream_under_pool(&engine, &tight_pool, sql);
        assert_eq!(
            spilled, expected,
            "spilled nav empty-frame mismatch for `{sql}`"
        );
        assert!(spill_bytes > 0, "expected `{sql}` to spill");
    }

    // 3. Correlated `IN (SELECT ROW_NUMBER() OVER (...) WHERE t2.grp = t1.grp)` must not hoist
    //    the correlated predicate out of the window function.
    execute_sql(
        &engine,
        "CREATE TABLE t1 (id INT PRIMARY KEY, grp INT, k INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t2 (id INT PRIMARY KEY, grp INT, v INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t1 VALUES (1, 1, 1), (2, 2, 1), (3, 2, 3)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t2 VALUES (10, 1, 100), (11, 1, 200), (12, 2, 50)",
    )
    .unwrap();
    let dec = query_rows(
        &engine,
        "SELECT id FROM t1 WHERE k IN (SELECT ROW_NUMBER() OVER (ORDER BY t2.v) FROM t2 WHERE t2.grp = t1.grp) ORDER BY id",
    );
    assert_eq!(dec, vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]);

    // 4. Lazy FIRST_VALUE with 40 KiB values spills cleanly under 128 KiB (streaming 1 row at a
    //    time), while a 200 KiB single value still rejects with MemoryBudgetExceeded.
    let tiny_pool = QueryMemoryPool::new(128 * 1024);
    let prep_spill =
        prepare_sql("SELECT FIRST_VALUE(repeat('x', 40000)) OVER () FROM win_nav WHERE id < 20")
            .unwrap();
    let st_ok = Arc::new(Statement::new().metered(Some(&tiny_pool)));
    let ro_ok = engine.begin_read_only();
    let mut rows_ok = 0usize;
    st_ok
        .run(&ro_ok, || {
            prep_spill.stream_query(&ro_ok, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    rows_ok += b.len();
                }
                Ok(())
            })
        })
        .expect("lazy 40 KiB FIRST_VALUE should spill cleanly under 128 KiB");
    drop(ro_ok);
    assert_eq!(rows_ok, 20);
    assert_eq!(tiny_pool.used(), 0);

    let prep_big =
        prepare_sql("SELECT FIRST_VALUE(repeat('x', 200000)) OVER () FROM win_nav WHERE id < 20")
            .unwrap();
    let st = Arc::new(Statement::new().metered(Some(&tiny_pool)));
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep_big.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("oversized 200 KiB window arg must reject under 128 KiB pool");
    drop(ro);
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert_eq!(tiny_pool.used(), 0);

    // 5. Invalid interval literals (`NaN`, `inf`, overflow HMS) must fail cleanly without panic.
    execute_sql(
        &engine,
        "CREATE TABLE ts_t (id INT PRIMARY KEY, ts TIMESTAMP)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO ts_t VALUES (1, TIMESTAMP '2026-01-01 00:00:00')",
    )
    .unwrap();
    for bad in [
        "NaN days",
        "inf days",
        "99999999999999999999999999999999:00",
    ] {
        let q = format!(
            "SELECT COUNT(*) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '{bad}' PRECEDING AND CURRENT ROW) FROM ts_t"
        );
        let ro = engine.begin_read_only();
        let res = rizzdb_query::execute_sql_query(&ro, &q);
        assert!(res.is_err(), "interval {bad:?} must be rejected cleanly");
    }

    assert_no_query_spill_files(&vfs, "window_empty_frames_decorrelate");
}

#[test]
fn window_range_unbounded_nulls_spilled_last_value_volatile_and_recursive_wide_rows() {
    let vfs = Arc::new(SimVfs::new(4920));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. `RANGE` offset + `UNBOUNDED` must preserve trailing/leading NULLs while bounded offset
    // frames still exclude NULLs.
    execute_sql(&engine, "CREATE TABLE rn (id INT PRIMARY KEY, x INT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO rn VALUES (1, 10), (2, 20), (3, 30), (4, NULL), (5, NULL)",
    )
    .unwrap();
    let asc_nulls_last = query_rows(
        &engine,
        "SELECT id, \
         COUNT(*) OVER (ORDER BY x ASC NULLS LAST RANGE BETWEEN 15 FOLLOWING AND UNBOUNDED FOLLOWING), \
         COUNT(*) OVER (ORDER BY x ASC NULLS LAST RANGE BETWEEN 15 FOLLOWING AND 20 FOLLOWING) \
         FROM rn ORDER BY id",
    );
    assert_eq!(
        asc_nulls_last,
        vec![
            vec![Value::Int32(1), Value::Int64(3), Value::Int64(1)],
            vec![Value::Int32(2), Value::Int64(2), Value::Int64(0)],
            vec![Value::Int32(3), Value::Int64(2), Value::Int64(0)],
            vec![Value::Int32(4), Value::Int64(2), Value::Int64(2)],
            vec![Value::Int32(5), Value::Int64(2), Value::Int64(2)],
        ]
    );
    let desc_nulls_first = query_rows(
        &engine,
        "SELECT id, \
         COUNT(*) OVER (ORDER BY x DESC NULLS FIRST RANGE BETWEEN UNBOUNDED PRECEDING AND 15 PRECEDING), \
         COUNT(*) OVER (ORDER BY x DESC NULLS FIRST RANGE BETWEEN 20 PRECEDING AND 15 PRECEDING) \
         FROM rn ORDER BY id",
    );
    assert_eq!(
        desc_nulls_first,
        vec![
            vec![Value::Int32(1), Value::Int64(3), Value::Int64(1)],
            vec![Value::Int32(2), Value::Int64(2), Value::Int64(0)],
            vec![Value::Int32(3), Value::Int64(2), Value::Int64(0)],
            vec![Value::Int32(4), Value::Int64(2), Value::Int64(2)],
            vec![Value::Int32(5), Value::Int64(2), Value::Int64(2)],
        ]
    );

    // 2. Spilled `LAST_VALUE` with invalid `Preceding` offset must return `InvalidQuery`, and
    // spilled sliding aggregate with volatile `FILTER (WHERE random() < 0.5)` must never produce
    // negative or out-of-window counts.
    execute_sql(
        &engine,
        "CREATE TABLE win_sp (id INT PRIMARY KEY, amt INT, body TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "w".repeat(1024);
    let vals: Vec<String> = (1..=350_i64)
        .map(|i| format!("({i}, {}, '{i:04}-{pad}')", i % 17))
        .collect();
    insert_chunked(&engine, "win_sp", &vals);

    let tight = QueryMemoryPool::new(128 * 1024);
    for bad_sql in [
        "SELECT LAST_VALUE(amt) OVER (ORDER BY body DESC ROWS BETWEEN -1 PRECEDING AND CURRENT ROW) FROM win_sp",
        "SELECT LAST_VALUE(amt) OVER (ORDER BY body DESC ROWS BETWEEN NULL::INT PRECEDING AND CURRENT ROW) FROM win_sp",
    ] {
        let prep = prepare_sql(bad_sql).unwrap();
        let st = Arc::new(Statement::new().metered(Some(&tight)));
        let ro = engine.begin_read_only();
        let err = st
            .run(&ro, || prep.stream_query(&ro, &[], |_| Ok(())))
            .expect_err("invalid spilled LAST_VALUE Preceding offset must fail");
        drop(ro);
        assert!(
            matches!(err, Error::InvalidQuery { .. }),
            "{bad_sql}: expected InvalidQuery, got {err:?}"
        );
    }

    execute_sql(&engine, "CREATE SEQUENCE vol_seq").unwrap();
    let vol_sql = "SELECT SUM(nextval('vol_seq')) \
                   OVER (ORDER BY body DESC ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM win_sp";
    let (vol_rows, spill_bytes, _) = stream_under_pool(&engine, &tight, vol_sql);
    assert!(spill_bytes > 0, "expected volatile sliding window to spill");
    assert_eq!(vol_rows.len(), 350);
    // Each row must evaluate `nextval` exactly once (1..=350): sliding window sums are exact.
    assert_eq!(vol_rows[0][0], Value::Int64(1 + 2));
    assert_eq!(vol_rows[1][0], Value::Int64(1 + 2 + 3));
    assert_eq!(vol_rows[348][0], Value::Int64(348 + 349 + 350));
    assert_eq!(vol_rows[349][0], Value::Int64(349 + 350));

    // 3. Spilled recursive `UNION` with wide rows must flush within `OUT_BATCH_BYTES` and honor
    // a tight query pool instead of buffering 1024 wide rows unmetered.
    let wide_pool = QueryMemoryPool::new(512 * 1024);
    let rec_sql = "WITH RECURSIVE r(n, s) AS ( \
                       SELECT 1, repeat('z', 20000) \
                       UNION \
                       SELECT n + 1, s FROM r WHERE n < 40 \
                   ) SELECT n FROM r ORDER BY n";
    let (rec_rows, rec_spill, _) = stream_under_pool(&engine, &wide_pool, rec_sql);
    assert_eq!(rec_rows.len(), 40);
    assert!(rec_spill > 0, "expected wide recursive UNION to spill");
    assert_eq!(wide_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "window_range_unbounded_nulls_and_spills");
}

#[test]
fn pg_array_text_subscript_is_metered_and_late_top_n_fts_streams_lazily() {
    let vfs = Arc::new(SimVfs::new(4921));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. Subscripting a huge text-encoded PG array (`expr::eval_row` PG_ARRAY_INDEX) must meter
    // `parse_pg_array_metered` against `QueryMemoryPool` instead of allocating unmetered.
    let small_pool = QueryMemoryPool::new(512 * 1024);
    let prep_arr =
        prepare_sql("SELECT ('{' || repeat('a,', 25000) || 'a}')[1]").expect("prepare array");
    let st = Arc::new(Statement::new().metered(Some(&small_pool)));
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep_arr.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("large text array subscript must fail under tight QueryMemoryPool");
    drop(ro);
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert_eq!(small_pool.used(), 0);

    // 2. Late Top-N FTS fallback (`ORDER BY sort_key LIMIT 5` with non-FTS filter referencing
    // `body`) must stream and decorate lazily instead of eagerly materializing all matching rows.
    execute_sql(
        &engine,
        "CREATE TABLE docs_topn (id INT PRIMARY KEY, sort_key INT, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX ix_docs_topn ON docs_topn (body)",
    )
    .unwrap();
    let pad = "z".repeat(1000);
    let vals: Vec<String> = (1..=2000_i64)
        .map(|i| format!("({i}, {}, 'rust doc {i} {pad}')", 2001 - i))
        .collect();
    insert_chunked(&engine, "docs_topn", &vals);

    let fts_pool = QueryMemoryPool::new(1536 * 1024);
    let sql = "SELECT sort_key, length(body) FROM docs_topn \
               WHERE fts_match('ix_docs_topn', 'rust') AND body <> '' \
               ORDER BY sort_key LIMIT 5";
    let expected = query_rows(&engine, sql);
    let (got, _, _) = stream_under_pool(&engine, &fts_pool, sql);
    assert_eq!(got, expected);
    assert_eq!(got.len(), 5);
    assert_eq!(fts_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "late_top_n_fts_lazy_stream");
}

#[test]
fn exec_core_kernel_preagg_topn_and_dml_fk_are_metered() {
    let vfs = Arc::new(SimVfs::new(4922));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. Dense integer-key `Kernel` aggregation with wide key span (0..50_000) and multiple SUMs
    // must charge `Meter` and spill under a tight 2 MiB `QueryMemoryPool` instead of allocating
    // > 20 MiB unmetered dense lane arrays.
    execute_sql(
        &engine,
        "CREATE TABLE k_agg (k INT NOT NULL, c1 INT NOT NULL, c2 INT NOT NULL, c3 INT NOT NULL, c4 INT NOT NULL)",
    )
    .unwrap();
    let k_vals: Vec<String> = (0..1000_i64)
        .map(|i| {
            let k = if i == 999 { 50_000 } else { i * 50 };
            format!("({k}, {i}, {}, {}, {})", i + 1, i + 2, i + 3)
        })
        .collect();
    insert_chunked(&engine, "k_agg", &k_vals);

    let k_sql = "SELECT k, SUM(c1), SUM(c2), SUM(c3), SUM(c4) FROM k_agg GROUP BY k ORDER BY k";
    let k_expected = query_rows(&engine, k_sql);
    let k_pool = QueryMemoryPool::new(512 * 1024);
    let (k_got, _, _) = stream_under_pool(&engine, &k_pool, k_sql);
    assert_eq!(k_got, k_expected);
    assert_eq!(k_pool.used(), 0);

    // 2. `PreAggJoin::run_top_n` on a single-dimension star query with wide dimension text
    // columns must stream Stage-2 lazily and honor a tight `QueryMemoryPool` instead of
    // eagerly collecting all `LIMIT 200` wide rows unmetered.
    execute_sql(
        &engine,
        "CREATE TABLE dim_wide (id INT PRIMARY KEY, payload TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE fact_wide (id INT PRIMARY KEY, dim_id INT NOT NULL, v INT NOT NULL)",
    )
    .unwrap();
    let wide = "w".repeat(16 * 1024);
    let d_vals: Vec<String> = (1..=120_i64)
        .map(|i| format!("({i}, '{wide}_{i}')"))
        .collect();
    insert_chunked(&engine, "dim_wide", &d_vals);
    let f_vals: Vec<String> = (1..=600_i64)
        .map(|i| format!("({i}, {}, {i})", ((i - 1) % 120) + 1))
        .collect();
    insert_chunked(&engine, "fact_wide", &f_vals);

    let topn_sql = "SELECT d.id, d.payload, SUM(f.v) AS s \
                    FROM fact_wide f JOIN dim_wide d ON d.id = f.dim_id \
                    GROUP BY d.id, d.payload \
                    ORDER BY s DESC LIMIT 100";
    let topn_expected = query_rows(&engine, topn_sql);
    // 100 × 16 KiB = ~1.6 MiB total result; streaming one adaptive chunk at a time fits inside a
    // 1 MiB pool while eager Stage-2 collection would exceed it.
    let topn_pool = QueryMemoryPool::new(1024 * 1024);
    let (topn_got, _, _) = stream_under_pool(&engine, &topn_pool, topn_sql);
    assert_eq!(topn_got, topn_expected);
    assert_eq!(topn_pool.used(), 0);

    // 3. `Update::run` on an FK-referenced parent table must meter `changed_rows` against
    // `QueryMemoryPool` and fail cleanly with `MemoryBudgetExceeded` under a tiny pool.
    execute_sql(
        &engine,
        "CREATE TABLE fk_par (id INT PRIMARY KEY, u INT UNIQUE NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE fk_ch (id INT PRIMARY KEY, pid INT REFERENCES fk_par(u))",
    )
    .unwrap();
    let pad = "p".repeat(8 * 1024);
    let p_vals: Vec<String> = (1..=40_i64)
        .map(|i| format!("({i}, {i}, '{pad}')"))
        .collect();
    insert_chunked(&engine, "fk_par", &p_vals);

    let dml_pool = QueryMemoryPool::new(128 * 1024);
    let prep_upd = prepare_sql("UPDATE fk_par SET u = u + 1000").expect("prepare parent update");
    let st = Arc::new(Statement::new().metered(Some(&dml_pool)));
    let err = prep_upd
        .execute_with(&engine, &[], &st)
        .expect_err("wide parent UPDATE must enforce QueryMemoryPool on changed_rows");
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert_eq!(dml_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "exec_core_kernel_preagg_topn_and_dml_fk_are_metered");
}

#[test]
fn sql_recursive_cte_order_limit_and_binder_fixes() {
    let vfs = Arc::new(SimVfs::new(4923));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. P0: Recursive CTE with top-level ORDER BY / LIMIT / OFFSET must return Unsupported
    // (matching PostgreSQL 0A000) instead of silently dropping those clauses.
    for bad_sql in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5 ORDER BY n DESC) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5 LIMIT 2) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5 OFFSET 1) SELECT * FROM r",
    ] {
        let err = execute_sql(&engine, bad_sql).expect_err(bad_sql);
        assert!(
            matches!(err, Error::Unsupported { .. }),
            "expected Unsupported for `{bad_sql}`, got {err:?}"
        );
    }

    // 2. NATURAL FULL JOIN + ORDER BY on unprojected common column must sort by COALESCE(l, r).
    execute_sql(&engine, "CREATE TABLE nf1 (id INT, a TEXT)").unwrap();
    execute_sql(&engine, "CREATE TABLE nf2 (id INT, b TEXT)").unwrap();
    execute_sql(&engine, "INSERT INTO nf1 VALUES (2, 'l2'), (4, 'l4')").unwrap();
    execute_sql(&engine, "INSERT INTO nf2 VALUES (1, 'r1'), (3, 'r3')").unwrap();
    let nf_rows = query_rows(
        &engine,
        "SELECT a, b FROM nf1 NATURAL FULL JOIN nf2 ORDER BY id ASC",
    );
    assert_eq!(
        nf_rows,
        vec![
            vec![Value::Null, Value::text("r1")],
            vec![Value::text("l2"), Value::Null],
            vec![Value::Null, Value::text("r3")],
            vec![Value::text("l4"), Value::Null],
        ]
    );

    // 3. LIMIT/OFFSET expressions must go through TypeCoercer.
    let lim_u = query_rows(
        &engine,
        "SELECT id FROM nf1 ORDER BY id LIMIT (SELECT 1::INT2 UNION SELECT 1::INT8)",
    );
    assert_eq!(lim_u, vec![vec![Value::Int32(2)]]);
    let lim_dec = execute_sql(
        &engine,
        "SELECT id FROM nf1 ORDER BY id LIMIT (SELECT 1 UNION SELECT 1.0)",
    )
    .expect_err("Decimal LIMIT must be rejected at execution, not fail check_final_types");
    assert!(
        lim_dec
            .to_string()
            .contains("LIMIT expression must evaluate to integer"),
        "expected clean runtime integer check after coercion, got {lim_dec:?}"
    );
    let lim_c = query_rows(
        &engine,
        "SELECT id FROM nf1 ORDER BY id LIMIT CASE WHEN false THEN 1 ELSE '1' END",
    );
    assert_eq!(lim_c, vec![vec![Value::Int32(2)]]);

    // 4. Untyped NULL in window value functions and null-propagating scalar functions must bind.
    let null_win = query_rows(
        &engine,
        "SELECT FIRST_VALUE(NULL) OVER (), LAG(NULL) OVER (), ABS(NULL) FROM nf1 LIMIT 1",
    );
    assert_eq!(null_win, vec![vec![Value::Null, Value::Null, Value::Null]]);

    // 5. INSERT INTO t SELECT ... omitting trailing default columns must still coerce & validate.
    execute_sql(
        &engine,
        "CREATE TABLE ins_def (d DATE NOT NULL, x INT DEFAULT 7)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO ins_def SELECT '2024-01-15'").unwrap();
    let ins_rows = query_rows(&engine, "SELECT x FROM ins_def");
    assert_eq!(ins_rows, vec![vec![Value::Int32(7)]]);
    let bad_ins = execute_sql(
        &engine,
        "INSERT INTO ins_def SELECT 'not-a-date' WHERE false",
    );
    assert!(
        bad_ins.is_err(),
        "expected bind-time error on bad date literal"
    );

    // 6. LATERAL derived tables execute and invalid LATERAL forms return PG-compatible errors.
    let lat_rows = query_rows(
        &engine,
        "SELECT nf1.id, nf1.a, s.id FROM nf1, LATERAL (SELECT nf1.id) s ORDER BY nf1.id",
    );
    assert_eq!(
        lat_rows,
        vec![
            vec![Value::Int32(2), Value::text("l2"), Value::Int32(2)],
            vec![Value::Int32(4), Value::text("l4"), Value::Int32(4)],
        ]
    );
    let right_lat_err = execute_sql(
        &engine,
        "SELECT * FROM nf1 RIGHT JOIN LATERAL (SELECT nf1.id) s ON true",
    )
    .expect_err("RIGHT JOIN LATERAL referencing left side must fail");
    assert!(
        matches!(
            right_lat_err,
            Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidColumnReference,
                ..
            }
        ),
        "expected InvalidColumnReference (42P10) for RIGHT JOIN LATERAL, got {right_lat_err:?}"
    );
    let base_lat_err = execute_sql(&engine, "SELECT * FROM LATERAL nf1")
        .expect_err("LATERAL on base table must fail");
    assert!(
        matches!(
            base_lat_err,
            Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                ..
            }
        ),
        "expected Syntax (42601) for LATERAL base table, got {base_lat_err:?}"
    );
}

#[test]
fn exec_subq_decimal_range_lazy_subqueries_decorrelate_and_spill_fixes() {
    let vfs = Arc::new(SimVfs::new(4924));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. Exact Decimal RANGE frame bounds (0.40 - 0.30 == 0.10 must include 0.10, unlike f64).
    execute_sql(&engine, "CREATE TABLE dec_win (d DECIMAL(10, 2) NOT NULL)").unwrap();
    execute_sql(&engine, "INSERT INTO dec_win VALUES (0.10), (0.40)").unwrap();
    let dec_rows = query_rows(
        &engine,
        "SELECT d, COUNT(*) OVER (ORDER BY d RANGE BETWEEN DECIMAL '0.30' PRECEDING AND CURRENT ROW) \
         FROM dec_win ORDER BY d",
    );
    assert_eq!(dec_rows[0][1], Value::Int64(1));
    assert_eq!(dec_rows[1][1], Value::Int64(2));

    // 2. Lazy uncorrelated subqueries: CASE WHEN false & empty FROM must preserve short-circuiting.
    execute_sql(&engine, "CREATE TABLE two_rows (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO two_rows VALUES (1), (2)").unwrap();
    execute_sql(&engine, "CREATE TABLE empty_t (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE SEQUENCE lazy_seq START 1").unwrap();

    let case_ok = query_rows(
        &engine,
        "SELECT CASE WHEN false THEN (SELECT id FROM two_rows) ELSE 1 END",
    );
    assert_eq!(case_ok, vec![vec![Value::Int32(1)]]);

    let seq_case = query_rows(
        &engine,
        "SELECT CASE WHEN false THEN (SELECT nextval('lazy_seq')) ELSE 0 END",
    );
    assert_eq!(seq_case, vec![vec![Value::Int64(0)]]);
    assert_eq!(
        query_rows(&engine, "SELECT nextval('lazy_seq')"),
        vec![vec![Value::Int64(1)]],
        "untaken CASE branch must not advance lazy_seq"
    );

    let empty_res = query_rows(
        &engine,
        "SELECT * FROM empty_t WHERE id = (SELECT id FROM two_rows)",
    );
    assert!(empty_res.is_empty());

    // 3. Decorrelate must NOT rewrite volatile EXISTS subqueries.
    execute_sql(&engine, "CREATE SEQUENCE dec_seq START 1").unwrap();
    let dec_vol = query_rows(
        &engine,
        "SELECT t.id FROM two_rows t WHERE EXISTS (SELECT 1 FROM two_rows u WHERE u.id = t.id AND nextval('dec_seq') > 0) ORDER BY t.id",
    );
    assert_eq!(dec_vol.len(), 2);
    // Two outer rows × 1 matching inner probe each => nextval called twice (next value is 3).
    assert_eq!(
        query_rows(&engine, "SELECT nextval('dec_seq')"),
        vec![vec![Value::Int64(3)]]
    );

    // 4. COALESCE must guard correlated subqueries when an earlier argument is non-NULL.
    execute_sql(
        &engine,
        "CREATE TABLE coal_t (k INT PRIMARY KEY, non_null INT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO coal_t VALUES (1, 42)").unwrap();
    let coal_rows = query_rows(
        &engine,
        "SELECT COALESCE(t.non_null, (SELECT u.id FROM two_rows u WHERE u.id >= t.k)) FROM coal_t t",
    );
    assert_eq!(coal_rows, vec![vec![Value::Int32(42)]]);

    // 5. Window InMem -> Spilled fallback under mid-budget pool pressure.
    execute_sql(
        &engine,
        "CREATE TABLE win_mid (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "p".repeat(64);
    let w_vals: Vec<String> = (1..=6000_i64)
        .map(|i| format!("({i}, '{pad}_{i:04}')"))
        .collect();
    insert_chunked(&engine, "win_mid", &w_vals);
    let w_sql = "SELECT id, ROW_NUMBER() OVER (ORDER BY id), FIRST_VALUE(id) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM win_mid ORDER BY id";
    let w_expected = query_rows(&engine, w_sql);
    let w_pool = QueryMemoryPool::new(450 * 1024);
    let (w_got, w_spill, _) = stream_under_pool(&engine, &w_pool, w_sql);
    assert_eq!(w_got, w_expected);
    assert!(
        w_spill > 0,
        "expected window partition to spill under 450 KiB pool"
    );
    assert_eq!(w_pool.used(), 0);

    // 6. UNNEST on large text array must be metered against QueryMemoryPool.
    let unnest_pool = QueryMemoryPool::new(256 * 1024);
    let prep_u = prepare_sql("SELECT * FROM UNNEST(('{' || repeat('a,', 25000) || 'a}')::TEXT[])")
        .expect("prepare unnest");
    let st = Arc::new(Statement::new().metered(Some(&unnest_pool)));
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep_u.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("large UNNEST must fail under tight QueryMemoryPool");
    drop(ro);
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    assert_eq!(unnest_pool.used(), 0);

    // 7. Large uncorrelated `WHERE pad IN (SELECT ...)` spills via Semi-join under tight pool.
    let in_pool = QueryMemoryPool::new(384 * 1024);
    let in_sql = "SELECT id FROM win_mid WHERE pad IN (SELECT pad FROM win_mid) ORDER BY id";
    let in_expected = query_rows(&engine, in_sql);
    let (in_got, in_spill, _) = stream_under_pool(&engine, &in_pool, in_sql);
    assert_eq!(in_got, in_expected);
    assert!(
        in_spill > 0,
        "expected uncorrelated IN to spill via Semi-join"
    );
    assert_eq!(in_pool.used(), 0);

    // 8. CorrelatedLeftJoin spills its right side under tight pool instead of OOMing.
    let clj_sql = "SELECT a.id, b.id, b.pad FROM two_rows a LEFT JOIN win_mid b ON b.id = a.id AND EXISTS (SELECT 1 FROM two_rows c WHERE c.id = a.id AND c.id = b.id) ORDER BY a.id";
    let clj_expected = query_rows(&engine, clj_sql);
    let clj_pool = QueryMemoryPool::new(384 * 1024);
    let (clj_got, clj_spill, _) = stream_under_pool(&engine, &clj_pool, clj_sql);
    assert_eq!(clj_got, clj_expected);
    assert!(
        clj_spill > 0,
        "expected CorrelatedLeftJoin right side to spill"
    );
    assert_eq!(clj_pool.used(), 0);
    assert_no_query_spill_files(
        &vfs,
        "exec_subq_decimal_range_lazy_subqueries_decorrelate_and_spill_fixes",
    );
}

#[test]
fn exec_subq_and_sql_r4_fixes() {
    let vfs = Arc::new(SimVfs::new(4925));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. Multi-IN spill (2+ uncorrelated `IN (SELECT ...)` conjuncts) must not panic on slot OOB.
    execute_sql(
        &engine,
        "CREATE TABLE win_mid (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "p".repeat(64);
    let w_vals: Vec<String> = (1..=6000_i64)
        .map(|i| format!("({i}, '{pad}_{i:04}')"))
        .collect();
    insert_chunked(&engine, "win_mid", &w_vals);
    let multi_in_sql = "SELECT id FROM win_mid WHERE pad IN (SELECT pad FROM win_mid) AND pad IN (SELECT pad FROM win_mid) ORDER BY id LIMIT 20";
    let multi_in_expected = query_rows(&engine, multi_in_sql);
    let multi_in_pool = QueryMemoryPool::new(384 * 1024);
    let (multi_in_got, multi_in_spill, _) =
        stream_under_pool(&engine, &multi_in_pool, multi_in_sql);
    assert_eq!(multi_in_got, multi_in_expected);
    assert!(
        multi_in_spill > 0,
        "expected multi-IN query to spill via Semi-join"
    );
    assert_eq!(multi_in_pool.used(), 0);

    // 2. Ungrouped aggregate on empty table must NOT swallow scalar subquery CardinalityViolation.
    execute_sql(&engine, "CREATE TABLE empty_t (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE two_rows (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO two_rows VALUES (1), (2)").unwrap();
    let err = execute_sql(
        &engine,
        "SELECT count(*), (SELECT id FROM two_rows) FROM empty_t",
    )
    .expect_err("ungrouped aggregate over empty table must raise CardinalityViolation");
    assert!(
        matches!(err, Error::CardinalityViolation { .. }),
        "expected CardinalityViolation, got {err:?}"
    );
    assert!(
        query_rows(&engine, "SELECT (SELECT id FROM two_rows) FROM empty_t").is_empty(),
        "non-aggregate query on empty table still yields 0 rows"
    );

    // 3. Window PartitionSpool::InMem -> eval_partition_in_mem -> Spilled fallback under Statement.
    execute_sql(
        &engine,
        "CREATE TABLE win_inmem (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .unwrap();
    let w_pad = "w".repeat(128);
    let im_vals: Vec<String> = (1..=800_i64)
        .map(|i| format!("({i}, '{w_pad}_{i:04}')"))
        .collect();
    insert_chunked(&engine, "win_inmem", &im_vals);
    let im_sql = "SELECT id, LAG(pad) OVER (ORDER BY id), LEAD(pad) OVER (ORDER BY id), FIRST_VALUE(pad) OVER (ORDER BY id), LAST_VALUE(pad) OVER (ORDER BY id) FROM win_inmem ORDER BY id LIMIT 10";
    let im_expected = query_rows(&engine, im_sql);
    let im_pool = QueryMemoryPool::new(512 * 1024);
    let (im_got, im_spill, _) = stream_under_pool(&engine, &im_pool, im_sql);
    assert_eq!(im_got, im_expected);
    assert!(
        im_spill > 0,
        "expected eval_partition_in_mem soft reservation to trigger spilled window fallback"
    );
    assert_eq!(im_pool.used(), 0);

    // 4. decorrelate::semi_join volatile LHS & correlated LHS subquery.
    execute_sql(&engine, "CREATE SEQUENCE s_semi").unwrap();
    execute_sql(&engine, "CREATE TABLE a (id INT PRIMARY KEY, k INT)").unwrap();
    execute_sql(&engine, "CREATE TABLE b (id INT PRIMARY KEY, k INT, x INT)").unwrap();
    execute_sql(&engine, "CREATE TABLE c (id INT PRIMARY KEY, z INT)").unwrap();
    execute_sql(&engine, "INSERT INTO a VALUES (1, 10), (2, 10), (3, 10)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO b VALUES (1, 10, 1), (2, 10, 2), (3, 10, 99)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO c VALUES (1, 1), (2, 2), (3, 5)").unwrap();
    let semi_vol = query_rows(
        &engine,
        "SELECT id FROM a WHERE nextval('s_semi') IN (SELECT x FROM b WHERE b.k = a.k) ORDER BY id",
    );
    assert_eq!(semi_vol, vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]);
    assert_eq!(
        query_rows(&engine, "SELECT nextval('s_semi')"),
        vec![vec![Value::Int64(4)]],
        "volatile IN LHS must be evaluated exactly once per outer row"
    );
    let semi_corr_lhs = query_rows(
        &engine,
        "SELECT id FROM a WHERE (SELECT c.z FROM c WHERE c.id = a.id) IN (SELECT b.x FROM b WHERE b.k = a.k) ORDER BY id",
    );
    assert_eq!(
        semi_corr_lhs,
        vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]
    );

    // 5. Lazy uncorrelated subqueries outside aggregates in GROUP BY / HAVING.
    let grp_case = query_rows(
        &engine,
        "SELECT k, CASE WHEN count(*) > 0 THEN (SELECT max(x) FROM b) ELSE 0 END FROM a GROUP BY k ORDER BY k",
    );
    assert_eq!(grp_case, vec![vec![Value::Int32(10), Value::Int32(99)]]);
    let grp_hav = query_rows(
        &engine,
        "SELECT k FROM a GROUP BY k HAVING count(*) > 0 AND (SELECT count(*) FROM b) > 0 ORDER BY k",
    );
    assert_eq!(grp_hav, vec![vec![Value::Int32(10)]]);

    // 6. Volatile short-circuit guards must evaluate exactly once per row.
    execute_sql(&engine, "CREATE SEQUENCE s_coal").unwrap();
    let coal_vol = query_rows(
        &engine,
        "SELECT COALESCE(nextval('s_coal'), (SELECT id FROM two_rows WHERE id = a.id)) FROM a ORDER BY a.id",
    );
    assert_eq!(
        coal_vol,
        vec![
            vec![Value::Int64(1)],
            vec![Value::Int64(2)],
            vec![Value::Int64(3)]
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('s_coal')"),
        vec![vec![Value::Int64(4)]],
        "COALESCE volatile arg must evaluate once per row"
    );
    execute_sql(&engine, "CREATE SEQUENCE s_case").unwrap();
    let case_vol = query_rows(
        &engine,
        "SELECT CASE WHEN nextval('s_case') % 2 = 1 THEN (SELECT max(id) FROM two_rows WHERE id >= 1) ELSE 0 END FROM a ORDER BY a.id",
    );
    assert_eq!(
        case_vol,
        vec![
            vec![Value::Int32(2)],
            vec![Value::Int32(0)],
            vec![Value::Int32(2)],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('s_case')"),
        vec![vec![Value::Int64(4)]],
        "CASE volatile condition must evaluate once per row and match between Apply guard and outer CASE"
    );

    // 7. Derived tables & CTEs expose post-coercion output_schema.
    let num_sub = query_rows(
        &engine,
        "SELECT sub.x FROM (SELECT '1.5'::NUMERIC AS x) sub",
    );
    assert_eq!(num_sub.len(), 1);
    assert!(
        matches!(num_sub[0][0], Value::Decimal(d) if d.to_string().starts_with("1.5")),
        "expected 1.5 decimal from derived table, got {:?}",
        num_sub[0][0]
    );
    let case_sub = query_rows(
        &engine,
        "SELECT sub.v + 1 FROM (SELECT CASE WHEN true THEN '1' ELSE 2 END AS v) sub",
    );
    assert_eq!(case_sub, vec![vec![Value::Int32(2)]]);
    let date_sub = query_rows(
        &engine,
        "SELECT sub.v FROM (SELECT CASE WHEN true THEN '2024-01-01' ELSE DATE '2024-01-02' END AS v) sub",
    );
    assert_eq!(date_sub.len(), 1);
    assert!(matches!(date_sub[0][0], Value::Date(_)));
    let cte_coal = query_rows(
        &engine,
        "WITH c AS (SELECT COALESCE('1', 2) AS v) SELECT v + 10 FROM c",
    );
    assert_eq!(cte_coal, vec![vec![Value::Int32(11)]]);
    execute_sql(&engine, "CREATE TABLE nj1 (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE nj2 (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO nj1 VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO nj2 VALUES (2)").unwrap();
    let nj_rows = query_rows(
        &engine,
        "SELECT id FROM (SELECT * FROM nj1 NATURAL FULL JOIN nj2) sub ORDER BY id",
    );
    assert_eq!(nj_rows, vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]);

    // 8. DecimalLiteral target-type validation in UPDATE SET & ON CONFLICT DO UPDATE SET.
    execute_sql(
        &engine,
        "CREATE TABLE empty_dt (id INT PRIMARY KEY, d DATE, s TEXT)",
    )
    .unwrap();
    assert!(
        execute_sql(&engine, "UPDATE empty_dt SET d = 1.5").is_err(),
        "UPDATE date = 1.5 must fail at bind time"
    );
    assert!(
        execute_sql(&engine, "UPDATE empty_dt SET s = 1.5").is_err(),
        "UPDATE text = 1.5 must fail at bind time"
    );
    assert!(
        execute_sql(
            &engine,
            "INSERT INTO empty_dt VALUES (1, DATE '2024-01-01', 'a') ON CONFLICT (id) DO UPDATE SET d = 1.5"
        )
        .is_err(),
        "ON CONFLICT DO UPDATE date = 1.5 must fail at bind time"
    );

    // 9. IN (SELECT ...) enforces comparability check while allowing untyped NULL.
    assert!(
        execute_sql(&engine, "SELECT 1 IN (SELECT 'hello')").is_err(),
        "1 IN (SELECT 'hello') must fail at bind time"
    );
    assert!(
        execute_sql(&engine, "SELECT DATE '2024-01-01' IN (SELECT 1)").is_err(),
        "DATE IN (SELECT 1) must fail at bind time"
    );
    assert_eq!(
        query_rows(&engine, "SELECT 1 IN (SELECT NULL)"),
        vec![vec![Value::Null]]
    );

    // 10. RETURNING subqueries observe the pre-statement snapshot in INSERT/UPDATE/DELETE.
    execute_sql(
        &engine,
        "CREATE TABLE ret_t (id INT PRIMARY KEY, v INT NOT NULL)",
    )
    .unwrap();
    let ins_ret = query_rows(
        &engine,
        "INSERT INTO ret_t VALUES (1, 10), (2, 20) RETURNING id, (SELECT count(*) FROM ret_t)",
    );
    assert_eq!(
        ins_ret,
        vec![
            vec![Value::Int32(1), Value::Int64(0)],
            vec![Value::Int32(2), Value::Int64(0)]
        ]
    );
    let upd_ret = query_rows(
        &engine,
        "UPDATE ret_t SET v = v + 100 RETURNING id, v, (SELECT sum(v) FROM ret_t)",
    );
    assert_eq!(
        upd_ret,
        vec![
            vec![Value::Int32(1), Value::Int32(110), Value::Int64(30)],
            vec![Value::Int32(2), Value::Int32(120), Value::Int64(30)]
        ]
    );
    let del_ret = query_rows(
        &engine,
        "DELETE FROM ret_t WHERE id = 1 RETURNING id, (SELECT count(*) FROM ret_t)",
    );
    assert_eq!(del_ret, vec![vec![Value::Int32(1), Value::Int64(2)]]);

    assert_no_query_spill_files(&vfs, "exec_subq_and_sql_r4_fixes");
}

#[test]
fn exec_core_r4_extreme_array_metering_and_pre_agg_join_fixes() {
    let vfs = Arc::new(SimVfs::new(4930));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

    // 1. MIN/MAX on large Text payloads (both vectorized Extremes::Generic and row AggState::Extreme)
    //    and GROUP BY Array keys must be metered against QueryMemoryPool and spill cleanly.
    execute_sql(
        &engine,
        "CREATE TABLE wide_agg (id INT PRIMARY KEY, grp INT NOT NULL, txt TEXT NOT NULL, arr TEXT[] NOT NULL)",
    )
    .unwrap();
    let pad = "m".repeat(128);
    let rows: Vec<String> = (1..=2500_i64)
        .map(|i| format!("({i}, {i}, '{pad}_{i:04}', ARRAY['{pad}_{i:04}', 'b'])"))
        .collect();
    insert_chunked(&engine, "wide_agg", &rows);

    let ext_vec_sql = "SELECT grp, MIN(txt), MAX(txt) FROM wide_agg GROUP BY grp ORDER BY grp";
    let ext_vec_exp = query_rows(&engine, ext_vec_sql);
    let ext_pool = QueryMemoryPool::new(512 * 1024);
    let (ext_vec_got, ext_vec_spill, _) = stream_under_pool(&engine, &ext_pool, ext_vec_sql);
    assert_eq!(ext_vec_got, ext_vec_exp);
    assert!(
        ext_vec_spill > 0,
        "expected MIN/MAX(TEXT) vectorized aggregator to spill under 512 KiB budget"
    );
    assert_eq!(ext_pool.used(), 0);

    let ext_row_sql =
        "SELECT grp, MAX(txt) FILTER (WHERE id > 0) FROM wide_agg GROUP BY grp ORDER BY grp";
    let ext_row_exp = query_rows(&engine, ext_row_sql);
    let ext_row_pool = QueryMemoryPool::new(512 * 1024);
    let (ext_row_got, ext_row_spill, _) = stream_under_pool(&engine, &ext_row_pool, ext_row_sql);
    assert_eq!(ext_row_got, ext_row_exp);
    assert!(
        ext_row_spill > 0,
        "expected MIN/MAX(TEXT) FILTER (AggState::Extreme) to spill under 512 KiB budget"
    );
    assert_eq!(ext_row_pool.used(), 0);

    let arr_grp_sql = "SELECT arr, COUNT(*) FROM wide_agg GROUP BY arr ORDER BY arr";
    let arr_grp_exp = query_rows(&engine, arr_grp_sql);
    let arr_pool = QueryMemoryPool::new(512 * 1024);
    let (arr_grp_got, arr_grp_spill, _) = stream_under_pool(&engine, &arr_pool, arr_grp_sql);
    assert_eq!(arr_grp_got, arr_grp_exp);
    assert!(
        arr_grp_spill > 0,
        "expected GROUP BY TEXT[] to meter ColumnVec::Array keys and spill under 512 KiB budget"
    );
    assert_eq!(arr_pool.used(), 0);

    // 2. PreAggJoin: fallible aggregate expressions on unmatched fact rows must not raise errors,
    //    and widened Stage-1 integer SUM prevents spurious i64 overflow on unmatched/merged FKs.
    execute_sql(
        &engine,
        "CREATE TABLE paj_dim (id BIGINT PRIMARY KEY, grp TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE paj_fact (id BIGINT PRIMARY KEY, fk BIGINT NOT NULL, val BIGINT NOT NULL, denom INT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO paj_dim VALUES (1, 'merged'), (2, 'merged'), (3, 'solo')",
    )
    .unwrap();
    let mut fact_rows = vec![
        // fk=1 sums to 12e18 (> i64::MAX), fk=2 sums to -5e18 -> merged group 'merged' sums to 7e18 (fits i64!).
        "(1, 1, 6000000000000000000, 1)".to_owned(),
        "(2, 1, 6000000000000000000, 1)".to_owned(),
        "(3, 2, -5000000000000000000, 1)".to_owned(),
        // Unmatched fk=999 has denom=0 AND sum > i64::MAX; must be ignored by INNER JOIN.
        "(4, 999, 6000000000000000000, 0)".to_owned(),
        "(5, 999, 6000000000000000000, 0)".to_owned(),
    ];
    // Add enough rows on fk=3 so fact_rows >= 4 * dim_rows triggers star-schema PreAggJoin.
    for id in 6..=60_i64 {
        fact_rows.push(format!("({id}, 3, 10, 2)"));
    }
    insert_chunked(&engine, "paj_fact", &fact_rows);

    // 2a. Fallible expression (100 / denom) must not evaluate on unmatched fk=999 (denom=0).
    let div_rows = query_rows(
        &engine,
        "SELECT d.grp, SUM(100 / f.denom) FROM paj_fact f JOIN paj_dim d ON f.fk = d.id GROUP BY d.grp ORDER BY d.grp",
    );
    assert_eq!(
        div_rows,
        vec![
            vec![Value::text("merged"), Value::Int64(300)],
            vec![Value::text("solo"), Value::Int64(55 * 50)],
        ]
    );

    // 2b. Reagg PreAggJoin widens integer SUM so fk=1 (12e18) + fk=2 (-5e18) = 7e18 succeeds
    //     AND unmatched fk=999 (12e18) does not overflow!
    let reagg_sql = "SELECT d.grp, SUM(f.val) FROM paj_fact f JOIN paj_dim d ON f.fk = d.id GROUP BY d.grp ORDER BY d.grp";
    let reagg_plan = match execute_sql(&engine, &format!("EXPLAIN {reagg_sql}")).unwrap() {
        rizzdb_query::SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        reagg_plan.contains("PreAggJoin paj_dim on=(id) reagg"),
        "expected PreAggJoin reagg in EXPLAIN, got:\n{reagg_plan}"
    );
    assert_eq!(
        query_rows(&engine, reagg_sql),
        vec![
            vec![
                Value::text("merged"),
                Value::Int64(7_000_000_000_000_000_000)
            ],
            vec![Value::text("solo"), Value::Int64(550)],
        ]
    );

    // 2c. PK-preserving PreAggJoin Top-N plans `top_n=5` and bails out at runtime to full dim join
    //     when any Stage-1 group overflows its narrow SUM target, dropping unmatched fk=999 before narrowing.
    let topn_sql = "SELECT d.id, d.grp, SUM(f.val) AS total FROM paj_fact f JOIN paj_dim d ON f.fk = d.id WHERE d.id >= 2 GROUP BY d.id, d.grp ORDER BY total DESC LIMIT 5";
    let topn_plan = match execute_sql(&engine, &format!("EXPLAIN {topn_sql}")).unwrap() {
        rizzdb_query::SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        topn_plan.contains("PreAggJoin paj_dim on=(id) top_n=5"),
        "expected PreAggJoin top_n=5 in EXPLAIN, got:\n{topn_plan}"
    );
    assert_eq!(
        query_rows(&engine, topn_sql),
        vec![
            vec![Value::Int64(3), Value::text("solo"), Value::Int64(550)],
            vec![
                Value::Int64(2),
                Value::text("merged"),
                Value::Int64(-5_000_000_000_000_000_000),
            ],
        ]
    );

    // Non-widened COUNT(*) still uses PreAggJoin top_n=5.
    let cnt_plan = match execute_sql(
        &engine,
        "EXPLAIN SELECT d.id, COUNT(*) AS c FROM paj_fact f JOIN paj_dim d ON f.fk = d.id GROUP BY d.id ORDER BY c DESC LIMIT 5",
    )
    .unwrap()
    {
        rizzdb_query::SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        cnt_plan.contains("PreAggJoin paj_dim on=(id) top_n=5"),
        "expected PreAggJoin top_n=5 for non-widened COUNT(*), got:\n{cnt_plan}"
    );

    // 2d. Genuine overflow on matched fk=1 in PK-preserving query still returns NumericOverflow,
    //     even when ORDER BY d.id DESC LIMIT 1 would otherwise select fk=3 first!
    for ovf_sql in [
        "SELECT d.id, SUM(f.val) FROM paj_fact f JOIN paj_dim d ON f.fk = d.id GROUP BY d.id ORDER BY d.id LIMIT 5",
        "SELECT d.id, SUM(f.val) FROM paj_fact f JOIN paj_dim d ON f.fk = d.id GROUP BY d.id ORDER BY d.id DESC LIMIT 1",
    ] {
        let ovf = execute_sql(&engine, ovf_sql)
            .expect_err("genuine matched group overflow must still fail");
        assert!(
            matches!(ovf, Error::NumericOverflow),
            "expected NumericOverflow for `{ovf_sql}`, got {ovf:?}"
        );
    }

    assert_no_query_spill_files(
        &vfs,
        "exec_core_r4_extreme_array_metering_and_pre_agg_join_fixes",
    );
}

#[test]
fn speculative_spill_fallback_for_expr_join_union_distinct_and_aggregate() {
    let vfs = Arc::new(SimVfs::new(0x8f01));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sp_a (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sp_b (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    let pad = "p".repeat(160);
    let rows_a: Vec<String> = (0..600_i64)
        .map(|i| format!("({i}, {}, 'a-{i:04}-{pad}')", i % 200))
        .collect();
    let rows_b: Vec<String> = (0..600_i64)
        .map(|i| format!("({i}, {}, 'b-{i:04}-{pad}')", i % 200))
        .collect();
    insert_chunked(&engine, "sp_a", &rows_a);
    insert_chunked(&engine, "sp_b", &rows_b);

    let big_pool = Arc::new(QueryMemoryPool::new(32 << 20));
    let queries = [
        // 1. Expression-key hash join (exercises Build::try_new + JoinPlan::open + GraceJoinStep)
        "SELECT COUNT(*) FROM sp_a a JOIN sp_b b ON (a.k + 1) = (b.k + 1)",
        // 2. UNION distinct over wide rows (exercises UnionDistinctIter proactive spill)
        "SELECT COUNT(*) FROM (SELECT k, pad FROM sp_a UNION SELECT k, pad FROM sp_b) u",
        // 3. Grouped aggregate over wide keys (exercises fold_rows / fold_kernel SpeculativeGuard)
        "SELECT COUNT(*) FROM (SELECT pad, SUM(k) AS s FROM sp_a GROUP BY pad) g",
    ];

    for sql in queries {
        let (expected, _, _) = stream_under_pool(&engine, &big_pool, sql);
        for budget in [128 * 1024, 192 * 1024, 256 * 1024] {
            let tight = Arc::new(QueryMemoryPool::new(budget));
            let (got, _, _) = stream_under_pool(&engine, &tight, sql);
            assert_eq!(
                got, expected,
                "spill fallback mismatch for `{sql}` under {budget} B"
            );
            assert_eq!(tight.used(), 0, "leaked bytes for `{sql}` under {budget} B");
        }
    }
    assert_no_query_spill_files(&vfs, "speculative_spill_fallback_r7");
}

#[test]
fn exec_core_r8_speculative_spill_chunking_metering_and_cancel_fixes() {
    let vfs = Arc::new(SimVfs::new(0x8f08));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    let big_pool = Arc::new(QueryMemoryPool::new(64 << 20));

    // 1. PreAggJoin unprescanned wide dim: StreamingDimLookup + TopNStage2Iter ok(None) chunk clamp.
    execute_sql(
        &engine,
        "CREATE TABLE paj_w_dim (id BIGINT PRIMARY KEY, flag BIGINT NOT NULL, big TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE paj_w_fact (id BIGINT PRIMARY KEY, dim_id BIGINT NOT NULL, amt BIGINT NOT NULL)",
    )
    .unwrap();
    let wide = "w".repeat(1_500);
    // > 4,096 dim rows ensures dim is unprescanned (`SMALL_DIM_PRESCAN_ROWS = 4096`).
    let dim_rows: Vec<String> = (1..=4_200_i64)
        .map(|i| {
            let flag = i64::from(i > 250);
            format!("({i}, {flag}, '{wide}-{i:04}')")
        })
        .collect();
    let fact_rows: Vec<String> = (1..=4_200_i64)
        .map(|i| format!("({i}, {i}, {i})"))
        .collect();
    insert_chunked(&engine, "paj_w_dim", &dim_rows);
    insert_chunked(&engine, "paj_w_fact", &fact_rows);

    // 1a. TopNStage2Iter where the first 250 Stage-1 groups fail `d.flag = 1` (`Ok(None)` loop)
    //     must keep chunk_size bounded by observed wide dim rows + remaining_bytes().
    let topn_sql = "SELECT d.id, d.big, SUM(f.amt) AS s \
                    FROM paj_w_fact f JOIN paj_w_dim d ON f.dim_id = d.id \
                    WHERE d.flag = 1 \
                    GROUP BY d.id, d.big \
                    ORDER BY s ASC LIMIT 10";
    let (want_topn, _, _) = stream_under_pool(&engine, &big_pool, topn_sql);
    assert_eq!(want_topn.len(), 10);
    assert_eq!(want_topn[0][0], Value::Int64(251));
    let tight_topn = Arc::new(QueryMemoryPool::new(128 * 1024));
    let (got_topn, _, _) = stream_under_pool(&engine, &tight_topn, topn_sql);
    assert_eq!(got_topn, want_topn, "TopNStage2Iter wide-dim mismatch");
    assert_eq!(tight_topn.used(), 0);

    // 1b. StreamingDimLookup over unprescanned wide dim (ordered by non-Stage1 dim column)
    //     must chunk pk_points safely under a tight 192 KiB pool without OOM.
    let stream_sql = "SELECT d.id, d.big, SUM(f.amt) AS s \
                      FROM paj_w_fact f JOIN paj_w_dim d ON f.dim_id = d.id \
                      WHERE f.id <= 120 \
                      GROUP BY d.id, d.big \
                      ORDER BY d.id ASC LIMIT 15";
    let (want_stream, _, _) = stream_under_pool(&engine, &big_pool, stream_sql);
    assert_eq!(want_stream.len(), 15);
    let tight_stream = Arc::new(QueryMemoryPool::new(192 * 1024));
    let (got_stream, _, _) = stream_under_pool(&engine, &tight_stream, stream_sql);
    assert_eq!(
        got_stream, want_stream,
        "StreamingDimLookup wide-dim mismatch"
    );
    assert_eq!(tight_stream.used(), 0);

    // 2. Narrow multi-key hash join (`Groups<Vec<SqlSetKey>>`) must meter bucket capacity and
    //    key heap allocations and fall back cleanly to GraceJoinStep under a tight 128 KiB pool.
    execute_sql(
        &engine,
        "CREATE TABLE nk_a (id INT PRIMARY KEY, k1 SMALLINT NOT NULL, k2 BOOLEAN NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nk_b (id INT PRIMARY KEY, k1 SMALLINT NOT NULL, k2 BOOLEAN NOT NULL)",
    )
    .unwrap();
    let nk_rows: Vec<String> = (0..3_000_i64)
        .map(|i| format!("({i}, {}, {})", i % 1_500, i % 2 == 0))
        .collect();
    insert_chunked(&engine, "nk_a", &nk_rows);
    insert_chunked(&engine, "nk_b", &nk_rows);
    let nk_sql = "SELECT COUNT(*) FROM nk_a a JOIN nk_b b ON a.k1 = b.k1 AND a.k2 = b.k2";
    let (want_nk, _, _) = stream_under_pool(&engine, &big_pool, nk_sql);
    let tight_nk = Arc::new(QueryMemoryPool::new(128 * 1024));
    let (got_nk, spill_nk, _) = stream_under_pool(&engine, &tight_nk, nk_sql);
    assert_eq!(got_nk, want_nk, "narrow multi-key join mismatch");
    assert!(
        spill_nk > 0,
        "expected narrow multi-key Groups build to meter capacity + Vec<SqlSetKey> and spill under 128 KiB"
    );
    assert_eq!(tight_nk.used(), 0);

    // 3. SpilledDistinctIter duplicate-heavy partition must check cancellation inside its drain loop.
    execute_sql(
        &engine,
        "CREATE TABLE dup_dist (id INT PRIMARY KEY, grp INT NOT NULL, pad TEXT NOT NULL)",
    )
    .unwrap();
    let dpad = "d".repeat(120);
    let dup_rows: Vec<String> = (0..5_000_i64)
        .map(|i| {
            let g = if i < 4_200 { 1 } else { i };
            format!("({i}, {g}, '{dpad}-{g}')")
        })
        .collect();
    insert_chunked(&engine, "dup_dist", &dup_rows);
    let tight_dist = Arc::new(QueryMemoryPool::new(96 * 1024));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let st_cancel = Arc::new(
        Statement::new()
            .metered(Some(&tight_dist))
            .with_cancel_flag(cancel_flag.clone()),
    );
    let prep_dist = prepare_sql("SELECT DISTINCT grp, pad FROM dup_dist").unwrap();
    let ro = engine.begin_read_only();
    let mut batches_seen = 0usize;
    let res = st_cancel.run(&ro, || {
        prep_dist.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(b) = item
                && !b.is_empty()
            {
                batches_seen += 1;
                cancel_flag.store(true, Ordering::Relaxed);
            }
            Ok(())
        })
    });
    drop(ro);
    assert!(
        batches_seen >= 1,
        "expected at least one spilled distinct batch"
    );
    assert!(
        matches!(res, Err(Error::QueryCancelled { .. })),
        "SpilledDistinctIter must observe Statement cancel flag, got {res:?}"
    );
    assert_eq!(tight_dist.used(), 0);

    // 4. FTS top-k tie-page (`fts::open`) and `try_late_fts_top_k_ties` phase-2 `rows_by_id`
    //    must run under SpeculativeGuard and fall back cleanly to streaming/spilling under 128 KiB.
    execute_sql(
        &engine,
        "CREATE TABLE fts_wide (id BIGINT PRIMARY KEY, body TEXT NOT NULL, payload TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE FULLTEXT INDEX idx_fts_wide ON fts_wide (body)",
    )
    .unwrap();
    let fpad = "f".repeat(2_048);
    let fts_rows: Vec<String> = (1..=250_i64)
        .map(|i| format!("({i}, 'alpha token', '{fpad}-{i:03}')"))
        .collect();
    insert_chunked(&engine, "fts_wide", &fts_rows);

    for fts_sql in [
        // Exercises `fts::open` top-k tie-page fallback when wide rows overflow 128 KiB.
        "SELECT id, payload FROM fts_wide WHERE fts_match('alpha') ORDER BY bm25() DESC, id + 0 ASC LIMIT 10",
        // Exercises `try_late_fts_top_k_ties` phase-2 `rows_by_id` fallback when 60 wide winners overflow 128 KiB.
        "SELECT id, payload FROM fts_wide WHERE fts_match('alpha') ORDER BY bm25() DESC, id ASC LIMIT 60",
    ] {
        let (want_fts, _, _) = stream_under_pool(&engine, &big_pool, fts_sql);
        let tight_fts = Arc::new(QueryMemoryPool::new(128 * 1024));
        let (got_fts, _, _) = stream_under_pool(&engine, &tight_fts, fts_sql);
        assert_eq!(
            got_fts, want_fts,
            "FTS tight-pool fallback mismatch for `{fts_sql}`"
        );
        assert_eq!(tight_fts.used(), 0, "FTS leaked pool bytes for `{fts_sql}`");
    }

    assert_no_query_spill_files(&vfs, "exec_core_r8_fixes");
}

#[test]
fn exec_core_r9_adaptive_chunker_and_fanout_join_oracle() {
    for (seed, suffix) in [(0x6aa1_u64, ""), (0x6aa0_u64, " WITH (storage = 'column')")] {
        let vfs = Arc::new(SimVfs::new(seed));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let big_pool = Arc::new(QueryMemoryPool::new(64 * 1024 * 1024));

        // 1. Two-dim prescanned wide-payload star PreAggJoin under tight pool:
        //    `StreamingDimLookup` uses shared `AdaptiveChunker` + `prime_first_batch` even when
        //    both dimensions are prescanned, so wide joined batches chunk cleanly or fall back.
        execute_sql(
            &engine,
            &format!("CREATE TABLE d1 (id INT PRIMARY KEY, p1 TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE d2 (id INT PRIMARY KEY, p2 TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE f_star (id INT PRIMARY KEY, k1 INT NOT NULL, k2 INT NOT NULL, v INT NOT NULL){suffix}"),
        )
        .unwrap();
        let p1 = "a".repeat(1_500);
        let p2 = "b".repeat(1_500);
        let d1_rows: Vec<String> = (1..=16_i64)
            .map(|i| format!("({i}, '{p1}-{i:02}')"))
            .collect();
        let d2_rows: Vec<String> = (1..=16_i64)
            .map(|i| format!("({i}, '{p2}-{i:02}')"))
            .collect();
        let f_rows: Vec<String> = (0..512_i64)
            .map(|i| format!("({i}, {}, {}, {})", (i % 16) + 1, ((i / 16) % 16) + 1, i))
            .collect();
        insert_chunked(&engine, "d1", &d1_rows);
        insert_chunked(&engine, "d2", &d2_rows);
        insert_chunked(&engine, "f_star", &f_rows);

        let star_sql = "SELECT d1.id, d2.id, d1.p1, d2.p2, SUM(f.v) \
                        FROM f_star f \
                        JOIN d1 ON f.k1 = d1.id \
                        JOIN d2 ON f.k2 = d2.id \
                        GROUP BY d1.id, d2.id, d1.p1, d2.p2 \
                        ORDER BY d1.id, d2.id";
        let (want_star, _, _) = stream_under_pool(&engine, &big_pool, star_sql);
        assert_eq!(want_star.len(), 256);
        let tight_star = Arc::new(QueryMemoryPool::new(128 * 1024));
        let (got_star, _, _) = stream_under_pool(&engine, &tight_star, star_sql);
        assert_eq!(
            got_star, want_star,
            "2-dim prescanned star PreAggJoin mismatch"
        );
        assert_eq!(tight_star.used(), 0);

        // 2. Unindexed wide-TEXT Top-N (`LateMaterializeIter`) under tight pool:
        //    900 rows (>= 4 * LIMIT 200) triggers `try_run_late_top_n`; 200 winning rows × 2 KiB
        //    = ~400 KiB would OOM under fixed `LATE_FETCH_CHUNK = 256`; `AdaptiveChunker` chunks
        //    cleanly under 128 KiB (or falls back to spilling `RunSorter`).
        execute_sql(
            &engine,
            &format!("CREATE TABLE wide_topn (id INT PRIMARY KEY, score INT NOT NULL, body TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        let body = "w".repeat(2_048);
        let topn_rows: Vec<String> = (1..=900_i64)
            .map(|i| format!("({i}, {}, '{body}-{i:04}')", (i * 37) % 1_000))
            .collect();
        insert_chunked(&engine, "wide_topn", &topn_rows);

        let topn_sql =
            "SELECT id, score, body FROM wide_topn ORDER BY score DESC, id ASC LIMIT 200";
        let (want_topn, _, _) = stream_under_pool(&engine, &big_pool, topn_sql);
        assert_eq!(want_topn.len(), 200);
        let tight_topn = Arc::new(QueryMemoryPool::new(128 * 1024));
        let (got_topn, _, _) = stream_under_pool(&engine, &tight_topn, topn_sql);
        assert_eq!(
            got_topn, want_topn,
            "wide LateMaterializeIter Top-N mismatch"
        );
        assert_eq!(tight_topn.used(), 0);

        // 3. Intra-probe-row high-fanout join cursor oracle (> CHUNK_PAIRS=4096 matches on 1 key)
        //    across INNER, LEFT, RIGHT, FULL, SEMI (EXISTS), ANTI (NOT EXISTS), testing residual
        //    hits in chunk 2 only, in both chunks, and in neither chunk, under normal + tight pool.
        execute_sql(
            &engine,
            &format!("CREATE TABLE p_skew (id INT PRIMARY KEY, k INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE b_skew (id INT PRIMARY KEY, k INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO p_skew VALUES (1, 1), (2, 1), (3, 2)").unwrap();
        let mut b_rows: Vec<String> = (1..=4_600_i64).map(|i| format!("({i}, 1)")).collect();
        b_rows.push("(9999, 3)".to_owned());
        insert_chunked(&engine, "b_skew", &b_rows);

        let fanout_queries = [
            // Matches only in chunk 2 (> 4096).
            "SELECT p.id, b.id FROM p_skew p JOIN b_skew b ON p.k = b.k AND b.id = 4500 ORDER BY p.id, b.id",
            "SELECT p.id, b.id FROM p_skew p LEFT JOIN b_skew b ON p.k = b.k AND b.id = 4500 ORDER BY p.id, b.id",
            "SELECT p.id, b.id FROM p_skew p RIGHT JOIN b_skew b ON p.k = b.k AND b.id = 4500 WHERE b.id IN (1, 4500, 9999) ORDER BY p.id, b.id",
            "SELECT p.id, b.id FROM p_skew p FULL JOIN b_skew b ON p.k = b.k AND b.id = 4500 WHERE p.id IS NOT NULL OR b.id = 9999 ORDER BY p.id, b.id",
            "SELECT p.id FROM p_skew p WHERE EXISTS (SELECT 1 FROM b_skew b WHERE b.k = p.k AND b.id = 4500) ORDER BY p.id",
            "SELECT p.id FROM p_skew p WHERE NOT EXISTS (SELECT 1 FROM b_skew b WHERE b.k = p.k AND b.id = 4500) ORDER BY p.id",
            // Matches in BOTH chunk 1 and chunk 2.
            "SELECT p.id, b.id FROM p_skew p LEFT JOIN b_skew b ON p.k = b.k AND b.id IN (10, 4500) ORDER BY p.id, b.id",
            "SELECT p.id FROM p_skew p WHERE EXISTS (SELECT 1 FROM b_skew b WHERE b.k = p.k AND b.id IN (10, 4500)) ORDER BY p.id",
            "SELECT p.id FROM p_skew p WHERE NOT EXISTS (SELECT 1 FROM b_skew b WHERE b.k = p.k AND b.id IN (10, 4500)) ORDER BY p.id",
            // Matches in NEITHER chunk (all 4600 candidates rejected by residual).
            "SELECT p.id, b.id FROM p_skew p LEFT JOIN b_skew b ON p.k = b.k AND b.id = -1 ORDER BY p.id, b.id",
            "SELECT p.id FROM p_skew p WHERE NOT EXISTS (SELECT 1 FROM b_skew b WHERE b.k = p.k AND b.id = -1) ORDER BY p.id",
        ];
        for sql in fanout_queries {
            let (want, _, _) = stream_under_pool(&engine, &big_pool, sql);
            let tight = Arc::new(QueryMemoryPool::new(128 * 1024));
            let (got, _, _) = stream_under_pool(&engine, &tight, sql);
            assert_eq!(got, want, "high-fanout ProbeCursor mismatch for `{sql}`");
            assert_eq!(tight.used(), 0, "pool leak for `{sql}`");
        }

        // 4. Wide-payload CROSS JOIN with residual filter under tight pool + mid-fanout cancel.
        execute_sql(
            &engine,
            &format!("CREATE TABLE cj_a (id INT PRIMARY KEY, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE cj_b (id INT PRIMARY KEY, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        let cpad = "x".repeat(768);
        let ca_rows: Vec<String> = (1..=16_i64)
            .map(|i| format!("({i}, '{cpad}-a{i}')"))
            .collect();
        let cb_rows: Vec<String> = (1..=80_i64)
            .map(|i| format!("({i}, '{cpad}-b{i}')"))
            .collect();
        insert_chunked(&engine, "cj_a", &ca_rows);
        insert_chunked(&engine, "cj_b", &cb_rows);

        let cj_sql = "SELECT a.id, b.id, LENGTH(a.pad) + LENGTH(b.pad) \
                      FROM cj_a a CROSS JOIN cj_b b \
                      WHERE (a.id + b.id) % 5 = 0 \
                      ORDER BY a.id, b.id";
        let (want_cj, _, _) = stream_under_pool(&engine, &big_pool, cj_sql);
        let tight_cj = Arc::new(QueryMemoryPool::new(128 * 1024));
        let (got_cj, _, _) = stream_under_pool(&engine, &tight_cj, cj_sql);
        assert_eq!(got_cj, want_cj, "wide CROSS JOIN tight-pool mismatch");
        assert_eq!(tight_cj.used(), 0);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let st_cancel = Arc::new(
            Statement::new()
                .metered(Some(&tight_cj))
                .with_cancel_flag(cancel_flag.clone()),
        );
        let prep_cj =
            prepare_sql("SELECT p.id, b.id FROM p_skew p JOIN b_skew b ON p.k = b.k").unwrap();
        let ro = engine.begin_read_only();
        let mut seen = 0usize;
        let res = st_cancel.run(&ro, || {
            prep_cj.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item
                    && !b.is_empty()
                {
                    seen += 1;
                    cancel_flag.store(true, Ordering::Relaxed);
                }
                Ok(())
            })
        });
        drop(ro);
        assert!(seen >= 1);
        assert!(
            matches!(res, Err(Error::QueryCancelled { .. })),
            "high-fanout join must observe cancel flag, got {res:?}"
        );
        assert_eq!(tight_cj.used(), 0);

        assert_no_query_spill_files(&vfs, "exec_core_r9_oracle");
    }
}

#[test]
fn subquery_and_window_r10_invariants_and_spill_parity() {
    for (label, suffix) in [("row", ""), ("column", " WITH (storage = 'column')")] {
        let vfs = Arc::new(SimVfs::new(9401 + u64::from(!suffix.is_empty())));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let big_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));

        // 1. 2-level nested correlated SQL with derived table and CTE referencing parent's slot 2
        //    (verifies BoundSelect::verify_invariants depth-stack alignment end-to-end).
        execute_sql(
            &engine,
            &format!("CREATE TABLE g (id INT PRIMARY KEY){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE o (id INT PRIMARY KEY, b INT NOT NULL, c INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO g VALUES (1), (2)").unwrap();
        execute_sql(&engine, "INSERT INTO o VALUES (1, 10, 100), (2, 20, 200)").unwrap();
        for sql in [
            "SELECT g.id, (SELECT (SELECT sub.v FROM (SELECT o.c AS v) sub) FROM o WHERE o.id = g.id) FROM g ORDER BY g.id",
            "SELECT g.id, (SELECT (WITH cte AS (SELECT o.c AS v) SELECT v FROM cte) FROM o WHERE o.id = g.id) FROM g ORDER BY g.id",
        ] {
            let (rows, _, _) = stream_under_pool(&engine, &big_pool, sql);
            assert_eq!(
                rows,
                vec![
                    vec![Value::Int32(1), Value::Int32(100)],
                    vec![Value::Int32(2), Value::Int32(200)],
                ],
                "[{label}] nested correlated query mismatch: {sql}"
            );
        }

        // 2. Uncorrelated IN-to-Semi spill fallback must not break WHERE short-circuit error
        //    semantics (`WHERE x > 0 AND (10 / x) IN (SELECT y FROM big_rhs)`).
        execute_sql(
            &engine,
            &format!("CREATE TABLE sc_outer (id INT PRIMARY KEY, x INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE big_rhs (id INT PRIMARY KEY, y INT NOT NULL, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO sc_outer VALUES (1, 0), (2, 2), (3, 5)",
        )
        .unwrap();
        let rpad = "r".repeat(256);
        let rhs_rows: Vec<String> = (1..=300_i64)
            .map(|i| format!("({i}, {i}, '{rpad}-{i}')"))
            .collect();
        insert_chunked(&engine, "big_rhs", &rhs_rows);

        let sc_sql = "SELECT id FROM sc_outer WHERE x > 0 AND (10 / x) IN (SELECT y FROM big_rhs) ORDER BY id";
        let (want_sc, _, _) = stream_under_pool(&engine, &big_pool, sc_sql);
        assert_eq!(
            want_sc,
            vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
            "[{label}] in-memory short-circuit IN failed"
        );
        let tiny_in = Arc::new(QueryMemoryPool::new(24 * 1024));
        let st_in = Arc::new(Statement::new().metered(Some(&tiny_in)));
        let prep_in = prepare_sql(sc_sql).unwrap();
        let ro = engine.begin_read_only();
        let mut got_sc = Vec::new();
        let sc_res = st_in.run(&ro, || {
            prep_in.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    got_sc.extend(b.rows().map(|r| r.to_vec()));
                }
                Ok(())
            })
        });
        drop(ro);
        match sc_res {
            Ok(_) => assert_eq!(
                got_sc, want_sc,
                "[{label}] spilled short-circuit IN mismatch"
            ),
            Err(Error::MemoryBudgetExceeded { .. }) => {}
            Err(other) => panic!(
                "[{label}] spilled IN-to-Semi must not evaluate guarded 10/x (got {other:?})"
            ),
        }
        assert_eq!(tiny_in.used(), 0);

        // 3. `expr_is_pure_infallible` must not hoist dead branches containing fallible
        //    string/vararg calls with invalid arity or operand types.
        for dead_sql in [
            "SELECT id FROM sc_outer WHERE false AND EXISTS (SELECT 1 FROM sc_outer s WHERE LENGTH(s.x) > 0)",
            "SELECT id FROM sc_outer WHERE false AND EXISTS (SELECT 1 FROM sc_outer s WHERE OCTET_LENGTH(s.x) > 0)",
            "SELECT id FROM sc_outer WHERE false AND EXISTS (SELECT 1 FROM sc_outer s WHERE LENGTH('a', 'b') > 0)",
            "SELECT id FROM sc_outer WHERE false AND EXISTS (SELECT 1 FROM sc_outer s WHERE COALESCE() > 0)",
            "SELECT id FROM sc_outer WHERE false AND EXISTS (SELECT 1 FROM sc_outer s WHERE NULLIF(1) > 0)",
        ] {
            let (rows, _, _) = stream_under_pool(&engine, &big_pool, dead_sql);
            assert!(
                rows.is_empty(),
                "[{label}] dead branch should return empty without error: {dead_sql}"
            );
        }

        // 4. Running `COUNT(DISTINCT)` / `SUM(DISTINCT)` / `AVG(DISTINCT)` window spill parity
        //    and bounded RAM (`AggState::peek` without cloning HashSet).
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE w_dist (id INT PRIMARY KEY, grp INT NOT NULL, k INT NOT NULL, pad TEXT NOT NULL){suffix}"
            ),
        )
        .unwrap();
        let wpad = "w".repeat(512);
        let w_rows: Vec<String> = (1..=360_i64)
            .map(|i| format!("({i}, {}, {}, '{wpad}-{i}')", i % 3, i % 47))
            .collect();
        insert_chunked(&engine, "w_dist", &w_rows);

        let dist_sql = "SELECT id, \
            COUNT(DISTINCT k) OVER (PARTITION BY grp ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), \
            SUM(DISTINCT k) OVER (PARTITION BY grp ORDER BY id), \
            AVG(DISTINCT k) OVER (PARTITION BY grp ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) \
            FROM w_dist ORDER BY id";
        let (want_dist, _, _) = stream_under_pool(&engine, &big_pool, dist_sql);
        let tight_win = Arc::new(QueryMemoryPool::new(96 * 1024));
        let (got_dist, _, _) = stream_under_pool(&engine, &tight_win, dist_sql);
        assert_eq!(
            got_dist, want_dist,
            "[{label}] running DISTINCT window spill mismatch"
        );
        assert_eq!(tight_win.used(), 0);

        // 5. Spilled `LAST_VALUE` lazy peer-group evaluation + volatile `FIRST_VALUE` /
        //    `LAST_VALUE` / `NTH_VALUE` per-row parity.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE w_nav (id INT PRIMARY KEY, grp INT NOT NULL, denom INT NOT NULL, pad TEXT NOT NULL){suffix}"
            ),
        )
        .unwrap();
        let nav_pad = "n".repeat(1024);
        // 160 rows (~160 KiB > 64 KiB pool) grouped into pairs with equal `grp`; the FIRST row of
        // each peer group has `denom = 0` and the LAST row has `denom = 2`. `LAST_VALUE(10 / denom)
        // OVER (ORDER BY grp)` must evaluate `10 / denom` ONLY on the last peer row (`10 / 2 = 5`),
        // both in memory and when spilled!
        let nav_rows: Vec<String> = (0..160_i64)
            .map(|i| {
                let grp = i / 2;
                let denom = if i % 2 == 0 { 0 } else { 2 };
                format!("({i}, {grp}, {denom}, '{nav_pad}-{i}')")
            })
            .collect();
        insert_chunked(&engine, "w_nav", &nav_rows);

        let lazy_last_sql = "SELECT id, LAST_VALUE(10 / denom) OVER (ORDER BY grp RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) \
             FROM w_nav ORDER BY id";
        let (want_lazy, _, _) = stream_under_pool(&engine, &big_pool, lazy_last_sql);
        let tight_nav = Arc::new(QueryMemoryPool::new(64 * 1024));
        let (got_lazy, _, _) = stream_under_pool(&engine, &tight_nav, lazy_last_sql);
        assert_eq!(
            got_lazy, want_lazy,
            "[{label}] spilled LAST_VALUE peer-group lazy eval mismatch"
        );
        assert!(
            got_lazy
                .iter()
                .all(|r| matches!(r[1], Value::Int32(5) | Value::Int64(5))),
            "[{label}] expected all LAST_VALUE(10/denom) == 5, got {:?}",
            got_lazy.first()
        );
        assert_eq!(tight_nav.used(), 0);

        // Volatile `nextval` inside spilled FIRST_VALUE / LAST_VALUE / NTH_VALUE over RANGE peers
        // must evaluate once per emitted row (160 distinct values), never repeating one cached value.
        execute_sql(&engine, "CREATE SEQUENCE nav_seq_fv").unwrap();
        execute_sql(&engine, "CREATE SEQUENCE nav_seq_lv").unwrap();
        execute_sql(&engine, "CREATE SEQUENCE nav_seq_nv").unwrap();
        for (seq_name, win_sql) in [
            (
                "nav_seq_fv",
                "SELECT FIRST_VALUE(nextval('nav_seq_fv')) OVER (ORDER BY grp RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM w_nav",
            ),
            (
                "nav_seq_lv",
                "SELECT LAST_VALUE(nextval('nav_seq_lv')) OVER (ORDER BY grp RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM w_nav",
            ),
            (
                "nav_seq_nv",
                "SELECT NTH_VALUE(nextval('nav_seq_nv'), 1) OVER (ORDER BY grp RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM w_nav",
            ),
        ] {
            let (rows, _, _) = stream_under_pool(&engine, &tight_nav, win_sql);
            assert_eq!(rows.len(), 160, "[{label}] {seq_name} row count");
            let mut vals: Vec<i64> = rows
                .into_iter()
                .map(|r| match r[0] {
                    Value::Int64(n) => n,
                    ref other => panic!("[{label}] {seq_name} expected Int64, got {other:?}"),
                })
                .collect();
            vals.sort_unstable();
            vals.dedup();
            assert_eq!(
                vals.len(),
                160,
                "[{label}] {seq_name}: spilled volatile window nav must evaluate once per emitted row"
            );
            assert_eq!(tight_nav.used(), 0);
        }

        assert_no_query_spill_files(&vfs, "subquery_and_window_r10_oracle");
    }
}

#[test]
fn exec_core_r10_project_set_and_grace_headroom_oracle() {
    for (label, suffix) in [("row", ""), ("column", " WITH (storage = 'column')")] {
        let vfs = Arc::new(SimVfs::new(9501 + u64::from(!suffix.is_empty())));
        let cfg = EngineConfig {
            stream_batch_rows: 32,
            inline_value_threshold: 512,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs.clone(), cfg).unwrap();
        let big_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));

        // 1. Wide-row ProjectSet (`SELECT id, pad, generate_series(1, 1)` over 300 × 4 KiB rows =
        //    ~1.2 MiB): must stay bounded by `OUT_BATCH_BYTES` and `QueryMemoryPool` instead of
        //    accumulating 1,024 distinct wide rows in a single unmetered batch.
        execute_sql(
            &engine,
            &format!("CREATE TABLE ps_wide (id INT PRIMARY KEY, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        let wpad = "p".repeat(4096);
        let ps_rows: Vec<String> = (1..=200_i64)
            .map(|i| format!("({i}, '{wpad}-{i:03}')"))
            .collect();
        insert_chunked(&engine, "ps_wide", &ps_rows);

        let ps_sql = "SELECT id, pad, generate_series(1, 1) AS gs FROM ps_wide";
        let (mut want_ps, _, _) = stream_under_pool(&engine, &big_pool, ps_sql);
        want_ps.sort_by(|a, b| a[0].cmp(&b[0]));

        // Under a 256 KiB pool (much smaller than 800 KiB total), `ProjectSetIter::next` backed by
        // `MeteredBatchBuilder` must emit multiple bounded batches with zero pool leak and exact
        // row parity.
        let tight_ps = Arc::new(QueryMemoryPool::new(256 * 1024));
        let st_ps = Arc::new(Statement::new().metered(Some(&tight_ps)));
        let prep_ps = prepare_sql(ps_sql).unwrap();
        let ro = engine.begin_read_only();
        let mut got_ps = Vec::new();
        let mut batch_count = 0usize;
        let mut max_batch_rows = 0usize;
        st_ps
            .run(&ro, || {
                prep_ps.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(b) = item {
                        batch_count += 1;
                        max_batch_rows = max_batch_rows.max(b.len());
                        got_ps.extend(b.rows().map(|r| r.to_vec()));
                    }
                    Ok(())
                })
            })
            .unwrap();
        drop(ro);
        got_ps.sort_by(|a, b| a[0].cmp(&b[0]));
        assert_eq!(got_ps, want_ps, "[{label}] wide ProjectSet parity mismatch");
        assert!(
            batch_count >= 4 && max_batch_rows <= 64,
            "[{label}] ProjectSetIter must split wide rows into OUT_BATCH_BYTES-bounded batches \
             (batches={batch_count}, max_batch_rows={max_batch_rows})"
        );
        assert_eq!(
            tight_ps.used(),
            0,
            "[{label}] ProjectSetIter leaked pool bytes"
        );

        // Under an ultra-tight pool smaller than 1 batch of wide rows (24 KiB < 256 KiB
        // OUT_BATCH_BYTES, > 4 KiB single row), ProjectSetIter must still reject with
        // MemoryBudgetExceeded if a single wide batch would overflow rather than bypassing the
        // pool, and release all reservations cleanly.
        let micro_ps = Arc::new(QueryMemoryPool::new(24 * 1024));
        let st_micro = Arc::new(Statement::new().metered(Some(&micro_ps)));
        let ro = engine.begin_read_only();
        let micro_res = st_micro.run(&ro, || prep_ps.stream_query(&ro, &[], |_item| Ok(())));
        drop(ro);
        assert!(
            matches!(micro_res, Ok(_) | Err(Error::MemoryBudgetExceeded { .. })),
            "[{label}] unexpected error under micro pool: {micro_res:?}"
        );
        assert_eq!(micro_ps.used(), 0, "[{label}] micro pool leaked bytes");

        // 2. Spilled Grace hash-join build headroom + wide unmatched LEFT / RIGHT / FULL / ANTI
        //    chunks under tight pools where a spilled partition's build side nears pool capacity.
        execute_sql(
            &engine,
            &format!("CREATE TABLE j_left (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE j_right (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        let jpad = "j".repeat(1536);
        // 120 rows × 1.5 KiB = ~180 KiB per side; keys span both matching (`k = 1..=60`) and
        // unmatched (`k = 1001..=1060` on left, `2001..=2060` on right) plus one skewed key (`k = 1`)
        // concentrating 35 build rows (~56 KiB) in one spilled partition to pressure `try_load_build`
        // probe headroom under a 96 KiB pool!
        let left_rows: Vec<String> = (1..=120_i64)
            .map(|i| {
                let k = if i <= 35 {
                    1
                } else if i <= 60 {
                    i
                } else {
                    1000 + i
                };
                format!("({i}, {k}, '{jpad}-l{i:03}')")
            })
            .collect();
        let right_rows: Vec<String> = (1..=120_i64)
            .map(|i| {
                let k = if i <= 35 {
                    1
                } else if i <= 60 {
                    i
                } else {
                    2000 + i
                };
                format!("({i}, {k}, '{jpad}-r{i:03}')")
            })
            .collect();
        insert_chunked(&engine, "j_left", &left_rows);
        insert_chunked(&engine, "j_right", &right_rows);

        for join_sql in [
            "SELECT l.id, r.id, LENGTH(l.pad), LENGTH(r.pad) FROM j_left l INNER JOIN j_right r ON l.k = r.k AND (l.id + r.id) % 7 = 0 ORDER BY l.id, r.id",
            "SELECT l.id, r.id, LENGTH(l.pad), LENGTH(r.pad) FROM j_left l LEFT JOIN j_right r ON l.k = r.k AND (l.id + r.id) % 5 = 0 ORDER BY l.id, r.id NULLS LAST",
            "SELECT l.id, r.id, LENGTH(l.pad), LENGTH(r.pad) FROM j_left l RIGHT JOIN j_right r ON l.k = r.k AND (l.id + r.id) % 5 = 0 ORDER BY l.id NULLS LAST, r.id",
            "SELECT l.id, r.id, LENGTH(l.pad), LENGTH(r.pad) FROM j_left l FULL OUTER JOIN j_right r ON l.k = r.k AND (l.id + r.id) % 5 = 0 ORDER BY l.id NULLS LAST, r.id NULLS LAST",
        ] {
            let (want, _, _) = stream_under_pool(&engine, &big_pool, join_sql);
            for pool_kib in [96_usize, 160] {
                let tight_j = Arc::new(QueryMemoryPool::new(pool_kib * 1024));
                let (got, _, _) = stream_under_pool(&engine, &tight_j, join_sql);
                assert_eq!(
                    got, want,
                    "[{label}] Grace join headroom/unmatched mismatch at {pool_kib} KiB: {join_sql}"
                );
                assert_eq!(tight_j.used(), 0, "[{label}] leaked pool at {pool_kib} KiB");
            }
        }

        assert_no_query_spill_files(&vfs, "exec_core_r10_oracle");
    }
}

#[test]
fn combinatorial_window_spill_differential_oracle() {
    for (label, suffix) in [("row", ""), ("column", " WITH (storage = 'column')")] {
        let vfs = Arc::new(SimVfs::new(9601 + u64::from(!suffix.is_empty())));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let big_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));
        let tight_pool = Arc::new(QueryMemoryPool::new(48 * 1024));

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE win_comb (\
                 id INT PRIMARY KEY, \
                 p INT NOT NULL, \
                 o INT NOT NULL, \
                 v INT, \
                 grp INT, \
                 denom INT NOT NULL, \
                 pad TEXT NOT NULL\
                 ){suffix}"
            ),
        )
        .unwrap();
        // 3 partitions × 24 rows = 72 rows with peers (`o = (idx / 3) * 10`), NULLs in `v`/`grp`,
        // wide `pad` (1 KiB -> ~72 KiB > 48 KiB tight pool so EVERY query spills!), and `denom = 0`
        // strictly on interior rows (never the first/last/nth target of tested frames).
        let pad = "w".repeat(1024);
        let mut rows = Vec::with_capacity(72);
        let mut id = 1_i64;
        for p in 1..=3_i64 {
            for pos in 0..24_i64 {
                let o = (pos / 3) * 10;
                let v = if pos % 7 == 0 {
                    "NULL".to_owned()
                } else {
                    format!("{}", (p * 100) + pos * 3)
                };
                let grp = if pos % 5 == 0 {
                    "NULL".to_owned()
                } else {
                    format!("{}", (pos % 4) + 1)
                };
                // `denom = 0` on middle peer rows (pos % 3 == 1), non-zero on peer boundaries
                // (pos % 3 == 0 or 2), plus non-zero on positions 0, 1, 22, 23.
                let denom = if (3..=20).contains(&pos) && pos % 3 == 1 {
                    0
                } else {
                    (pos % 5) + 1
                };
                rows.push(format!(
                    "({id}, {p}, {o}, {v}, {grp}, {denom}, '{pad}-{id:03}')"
                ));
                id += 1;
            }
        }
        insert_chunked(&engine, "win_comb", &rows);

        // 1. Ranking + navigation functions (in-memory vs spilled exact parity).
        let nav_sql = "\
            SELECT id, \
                   ROW_NUMBER() OVER w, \
                   RANK() OVER w, \
                   DENSE_RANK() OVER w, \
                   PERCENT_RANK() OVER w, \
                   CUME_DIST() OVER w, \
                   NTILE(4) OVER w, \
                   LAG(v, 2, -9) OVER w, \
                   LEAD(v, 2, -9) OVER w \
            FROM win_comb \
            WINDOW w AS (PARTITION BY p ORDER BY o, id) \
            ORDER BY id";
        let (want, _, _) = stream_under_pool(&engine, &big_pool, nav_sql);
        let (got, sb, sf) = stream_under_pool(&engine, &tight_pool, nav_sql);
        assert_eq!(got, want, "[{label}] ranking/navigation spill mismatch");
        assert!(sb > 0 && sf > 0, "[{label}] expected nav query to spill");
        assert_eq!(tight_pool.used(), 0);

        // 2. Sweep aggregates (including DISTINCT) + FIRST_VALUE/LAST_VALUE/NTH_VALUE across all
        //    3 frame units (`ROWS`, `RANGE`, `GROUPS`) and 4 frame-bound patterns.
        let frames = [
            "ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
            "ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            "RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
            "RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            "GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            "GROUPS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
        ];
        for frame in frames {
            let agg_sql = format!(
                "SELECT id, \
                        COUNT(*) OVER (PARTITION BY p ORDER BY o {frame}), \
                        COUNT(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        SUM(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        AVG(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        MIN(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        MAX(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        COUNT(DISTINCT grp) OVER (PARTITION BY p ORDER BY o {frame}), \
                        SUM(DISTINCT grp) OVER (PARTITION BY p ORDER BY o {frame}), \
                        AVG(DISTINCT grp) OVER (PARTITION BY p ORDER BY o {frame}), \
                        FIRST_VALUE(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        LAST_VALUE(v) OVER (PARTITION BY p ORDER BY o {frame}), \
                        NTH_VALUE(v, 2) OVER (PARTITION BY p ORDER BY o {frame}), \
                        LENGTH(pad) \
                 FROM win_comb \
                 ORDER BY id"
            );
            let (want, _, _) = stream_under_pool(&engine, &big_pool, &agg_sql);
            let (got, sb, sf) = stream_under_pool(&engine, &tight_pool, &agg_sql);
            assert_eq!(
                got, want,
                "[{label}] window spill parity mismatch on {frame}"
            );
            assert!(
                sb > 0 && sf > 0,
                "[{label}] expected window query to spill on {frame} (bytes={sb}, files={sf})"
            );
            assert_eq!(tight_pool.used(), 0, "[{label}] leaked pool on {frame}");
        }

        // 3. Non-target-row error trap (`10 / denom`) + volatile `nextval` parity across
        //    `ROWS`, `RANGE`, and `GROUPS` frames for FIRST_VALUE / LAST_VALUE / NTH_VALUE.
        execute_sql(&engine, "CREATE SEQUENCE win_comb_seq START 1").unwrap();
        let target_frames = [
            "ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
            "RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
            "GROUPS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
        ];
        for frame in target_frames {
            // `denom` is non-zero at pos 0, 1, and every peer-group last row (`pos % 3 == 2`),
            // and 0 at interior `pos % 3 == 1` rows — so `FIRST_VALUE`, `LAST_VALUE`, and
            // `NTH_VALUE(..., 2)` must never evaluate `10 / denom` on the interior `denom = 0`
            // rows, AND must invoke volatile `nextval` identically in-memory vs spilled.
            let trap_sql = format!(
                "SELECT id, \
                        FIRST_VALUE(10 / denom) OVER (PARTITION BY p ORDER BY o {frame}), \
                        LAST_VALUE(10 / denom) OVER (PARTITION BY p ORDER BY o {frame}), \
                        NTH_VALUE(10 / denom, 2) OVER (PARTITION BY p ORDER BY o {frame}), \
                        FIRST_VALUE(nextval('win_comb_seq')) OVER (PARTITION BY p ORDER BY o {frame}), \
                        LAST_VALUE(nextval('win_comb_seq')) OVER (PARTITION BY p ORDER BY o {frame}), \
                        NTH_VALUE(nextval('win_comb_seq'), 2) OVER (PARTITION BY p ORDER BY o {frame}), \
                        LENGTH(pad) \
                 FROM win_comb \
                 ORDER BY id"
            );
            execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").unwrap();
            let (want, _, _) = stream_under_pool(&engine, &big_pool, &trap_sql);
            execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").unwrap();
            let (got, sb, sf) = stream_under_pool(&engine, &tight_pool, &trap_sql);
            assert_eq!(
                got, want,
                "[{label}] target-row trap / volatile nextval spill parity mismatch on {frame}"
            );
            assert!(
                sb > 0 && sf > 0,
                "[{label}] expected volatile/trap window query to spill on {frame}"
            );
            assert_eq!(tight_pool.used(), 0, "[{label}] leaked pool on {frame}");
        }

        // 4. Lazy target-row LAG / LEAD parity (fallible `10 / denom` + volatile `nextval`) across
        //    unmetered in-memory vs tight-pool spilled execution.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE win_lazy (\
                 id INT PRIMARY KEY, \
                 p INT NOT NULL, \
                 pos INT NOT NULL, \
                 lag_denom INT NOT NULL, \
                 lead_denom INT NOT NULL, \
                 fwd_denom INT NOT NULL, \
                 pad TEXT NOT NULL\
                 ){suffix}"
            ),
        )
        .expect("create win_lazy");
        let mut lazy_rows = Vec::with_capacity(40);
        let mut lid = 1_i64;
        for p in 1..=2_i64 {
            for pos in 0..20_i64 {
                // `lag_denom = 0` on the last 2 rows (never targeted by `LAG(..., 2)`).
                let lag_denom = if pos >= 18 { 0 } else { (pos % 5) + 1 };
                // `lead_denom = 0` and `fwd_denom = 0` on the first 2 rows (never targeted by
                // `LEAD(..., 2)` or `ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING`).
                let lead_denom = if pos < 2 { 0 } else { (pos % 5) + 1 };
                let fwd_denom = if pos < 2 { 0 } else { (pos % 5) + 1 };
                lazy_rows.push(format!(
                    "({lid}, {p}, {pos}, {lag_denom}, {lead_denom}, {fwd_denom}, '{pad}-{lid:03}')"
                ));
                lid += 1;
            }
        }
        insert_chunked(&engine, "win_lazy", &lazy_rows);

        let lag_lead_sql = "\
            SELECT id, \
                   LAG(10 / lag_denom, 2, -1) OVER w, \
                   LEAD(10 / lead_denom, 2, -1) OVER w, \
                   LAG(nextval('win_comb_seq'), 2, -1) OVER w, \
                   LEAD(nextval('win_comb_seq'), 2, -1) OVER w, \
                   LENGTH(pad) \
            FROM win_lazy \
            WINDOW w AS (PARTITION BY p ORDER BY pos) \
            ORDER BY id";
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let want_ll = query_rows(&engine, lag_lead_sql);
        let want_ll_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let (got_ll, sb_ll, sf_ll) = stream_under_pool(&engine, &tight_pool, lag_lead_sql);
        let got_ll_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        assert_eq!(got_ll, want_ll, "[{label}] LAG/LEAD lazy/volatile mismatch");
        assert_eq!(
            got_ll_seq, want_ll_seq,
            "[{label}] LAG/LEAD volatile nextval count mismatch"
        );
        assert!(
            sb_ll > 0 && sf_ll > 0,
            "[{label}] expected LAG/LEAD to spill"
        );

        // 5. Forward-shifted `2 FOLLOWING .. 3 FOLLOWING` frame parity: rows 0..2 (`fwd_denom = 0`)
        //    are outside every frame and must never be evaluated in-memory or spilled.
        let fwd_sql = "\
            SELECT id, \
                   SUM(10 / fwd_denom) OVER w, \
                   MIN(10 / fwd_denom) OVER w, \
                   MAX(10 / fwd_denom) OVER w, \
                   AVG(10 / fwd_denom) OVER w, \
                   SUM(nextval('win_comb_seq')) OVER w, \
                   MIN(nextval('win_comb_seq')) OVER w, \
                   LENGTH(pad) \
            FROM win_lazy \
            WINDOW w AS (PARTITION BY p ORDER BY pos ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) \
            ORDER BY id";
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let want_fwd = query_rows(&engine, fwd_sql);
        let want_fwd_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let (got_fwd, sb_fwd, sf_fwd) = stream_under_pool(&engine, &tight_pool, fwd_sql);
        let got_fwd_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        assert_eq!(
            got_fwd, want_fwd,
            "[{label}] forward-shifted 2 FOLLOWING..3 FOLLOWING parity mismatch"
        );
        assert_eq!(
            got_fwd_seq, want_fwd_seq,
            "[{label}] forward-shifted frame volatile nextval count mismatch"
        );
        assert!(
            sb_fwd > 0 && sf_fwd > 0,
            "[{label}] expected forward-shifted window query to spill"
        );

        // 6. Mixed volatile + DISTINCT tight-pool window query must never re-execute volatile call 0
        //    when call 1 (`COUNT(DISTINCT pad)`) requires spilled evaluation.
        let mixed_sql = "\
            SELECT id, \
                   LAG(nextval('win_comb_seq'), 1, 0) OVER w, \
                   COUNT(DISTINCT pad) OVER w \
            FROM win_comb \
            WINDOW w AS (PARTITION BY p ORDER BY o, id) \
            ORDER BY id";
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let want_mixed = query_rows(&engine, mixed_sql);
        let want_mixed_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let (got_mixed, sb_m, sf_m) = stream_under_pool(&engine, &tight_pool, mixed_sql);
        let got_mixed_seq = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        assert_eq!(
            got_mixed, want_mixed,
            "[{label}] mixed volatile + DISTINCT window parity mismatch"
        );
        assert_eq!(
            got_mixed_seq, want_mixed_seq,
            "[{label}] mixed volatile + DISTINCT re-executed volatile nextval on spill fallback"
        );
        // 3 partitions × 24 rows = 72 rows; LAG(..., 1) targets 23 rows/partition = 69 calls -> next is 70.
        assert_eq!(
            got_mixed_seq,
            vec![vec![Value::Int64(70)]],
            "[{label}] expected exactly 69 LAG nextval evaluations"
        );
        assert!(
            sb_m > 0 && sf_m > 0,
            "[{label}] expected mixed volatile + DISTINCT query to spill"
        );

        // 7. Distinct window calls with syntactically identical volatile ORDER BY must not be merged
        //    into one WindowSpecStream stage (each evaluates its own volatile ORDER BY).
        let vol_spec_sql = "\
            SELECT id, \
                   ROW_NUMBER() OVER (ORDER BY nextval('win_comb_seq')), \
                   ROW_NUMBER() OVER (ORDER BY nextval('win_comb_seq')) \
            FROM win_lazy \
            WHERE id <= 5 \
            ORDER BY id";
        execute_sql(&engine, "SELECT setval('win_comb_seq', 1, false)").expect("reset seq");
        let _ = query_rows(&engine, vol_spec_sql);
        let seq_after = query_rows(&engine, "SELECT nextval('win_comb_seq')");
        assert_eq!(
            seq_after,
            vec![vec![Value::Int64(11)]],
            "[{label}] two distinct volatile ORDER BY specs over 5 rows must invoke nextval 10 times"
        );

        assert_no_query_spill_files(&vfs, "combinatorial_window_spill_differential_oracle");
    }
}

#[test]
fn filter_null_bool_correlated_group_by_and_subquery_reorder_guards() {
    for (label, suffix) in [("row", ""), ("column", " WITH (storage = 'column')")] {
        let vfs = Arc::new(SimVfs::new(4935 + u64::from(!suffix.is_empty())));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        execute_sql(
            &engine,
            &format!("CREATE TABLE t (id INT PRIMARY KEY, x INT NOT NULL, z INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE u (id INT PRIMARY KEY, k INT NOT NULL, z INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE empty_t (id INT PRIMARY KEY, x INT NOT NULL){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE w (wid INT PRIMARY KEY, id INT NOT NULL, v INT NOT NULL){suffix}"
            ),
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO t VALUES (1, 0, 0), (2, 0, 1)").unwrap();
        execute_sql(&engine, "INSERT INTO u VALUES (1, 1, 0), (2, 999, 1)").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO w VALUES (1, 1, 10), (2, 1, 20), (3, 1, 30)",
        )
        .unwrap();

        // 1. Untyped-NULL predicates across WHERE / HAVING / JOIN ON and parameterized WHERE $1
        //    must return 0 rows cleanly (no `unreachable!("post_filter must be Bool")` panic),
        //    and a non-Bool runtime parameter must return `InvalidQuery` instead of panicking.
        for sql in [
            "SELECT id FROM t WHERE NULL",
            "SELECT id FROM t WHERE COALESCE(NULL, NULL)",
            "SELECT id FROM t WHERE CASE WHEN id > 0 THEN NULL END",
            "SELECT id FROM t GROUP BY id HAVING NULL",
            "SELECT t.id FROM t JOIN u ON NULL",
        ] {
            assert_eq!(
                query_rows(&engine, sql),
                Vec::<Vec<Value>>::new(),
                "[{label}] expected 0 rows for `{sql}`"
            );
        }
        let prep_param = prepare_sql("SELECT id FROM t WHERE $1").expect("prepare WHERE $1");
        {
            let ro = engine.begin_read_only();
            let mut got = Vec::new();
            prep_param
                .stream_query(&ro, &[Value::Null], |item| {
                    if let StreamItem::Batch(batch) = item {
                        for r in 0..batch.len() {
                            got.push(batch.columns().iter().map(|c| c.get(r)).collect::<Vec<_>>());
                        }
                    }
                    Ok(())
                })
                .expect("WHERE $1 with NULL param must succeed");
            assert!(got.is_empty(), "[{label}] WHERE $1=NULL must yield 0 rows");

            let err = prep_param
                .stream_query(&ro, &[Value::Int64(1)], |_| Ok(()))
                .expect_err("WHERE $1 with Int64 param must return InvalidQuery");
            assert!(
                matches!(err, Error::InvalidQuery { .. }),
                "[{label}] expected InvalidQuery for non-Bool WHERE $1, got {err:?}"
            );
        }

        // 2. Correlated GROUP BY on outer column at slot 0 must NOT satisfy ungrouped inner slot 0.
        let gb_err = execute_sql(
            &engine,
            "SELECT o.id, (SELECT i.id FROM u i GROUP BY o.id) FROM t o",
        )
        .expect_err("ungrouped local i.id must be rejected when grouping only by outer o.id");
        assert!(
            matches!(gb_err, Error::InvalidQuery { .. }),
            "[{label}] expected InvalidQuery for correlated GROUP BY slot collision, got {gb_err:?}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT o.id, (SELECT MAX(i.id) FROM u i GROUP BY o.id) FROM t o ORDER BY o.id",
            ),
            vec![
                vec![Value::Int32(1), Value::Int32(2)],
                vec![Value::Int32(2), Value::Int32(2)],
            ],
            "[{label}] valid correlated GROUP BY with aggregate must succeed"
        );

        // 3. `decorrelate` must neither hoist a fallible inner filter ahead of outer filters /
        //    empty outer tables nor suppress an earlier fallible outer filter.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM t WHERE t.x > 0 AND EXISTS (SELECT 1 FROM u WHERE 1 / u.z = 1 AND u.k = t.id)",
            ),
            Vec::<Vec<Value>>::new(),
            "[{label}] decorrelate must not hoist fallible inner filter past outer WHERE"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM empty_t WHERE EXISTS (SELECT 1 FROM u WHERE 1 / u.z = 1 AND u.k = empty_t.id)",
            ),
            Vec::<Vec<Value>>::new(),
            "[{label}] decorrelate must not hoist fallible inner filter on empty outer table"
        );
        let suppress_err = execute_sql(
            &engine,
            "SELECT id FROM t WHERE 1 / t.z = 1 AND EXISTS (SELECT 1 FROM u WHERE u.k = t.id AND u.id = 2)",
        )
        .expect_err("decorrelate must not suppress earlier DivisionByZero in WHERE");
        assert!(
            matches!(suppress_err, Error::DivisionByZero),
            "[{label}] expected DivisionByZero, got {suppress_err:?}"
        );

        // 4. `try_rewrite_uncorrelated_in_to_semi` under tight pool must never suppress an earlier
        //    fallible WHERE conjunct (`1 / t.z = 1`), while still spilling pure-infallible queries.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE t_in (id INT PRIMARY KEY, x INT NOT NULL, z INT NOT NULL, tag TEXT NOT NULL){suffix}"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE big_u (id INT PRIMARY KEY, pad TEXT NOT NULL){suffix}"),
        )
        .unwrap();
        let pad = "p".repeat(64);
        let vals: Vec<String> = (1..=5000_i64)
            .map(|i| format!("({i}, '{pad}_{i}')"))
            .collect();
        insert_chunked(&engine, "big_u", &vals);
        execute_sql(
            &engine,
            &format!("INSERT INTO t_in VALUES (1, 0, 0, 'nomatch'), (2, 0, 1, '{pad}_1')"),
        )
        .unwrap();

        let tight_pool = QueryMemoryPool::new(384 * 1024);
        let in_trap_sql = "SELECT id FROM t_in WHERE (1 / t_in.z = 1) AND (coalesce(t_in.tag, '') IN (SELECT pad FROM big_u))";
        let big_err = execute_sql(&engine, in_trap_sql)
            .expect_err("baseline IN query must raise DivisionByZero");
        assert!(
            matches!(big_err, Error::DivisionByZero),
            "[{label}] expected baseline DivisionByZero, got {big_err:?}"
        );
        let prep_in_trap = prepare_sql(in_trap_sql).expect("prepare IN trap");
        let st_trap = Arc::new(Statement::new().metered(Some(&tight_pool)));
        let ro = engine.begin_read_only();
        let tight_err = st_trap
            .run(&ro, || prep_in_trap.stream_query(&ro, &[], |_| Ok(())))
            .expect_err("tight-pool IN fallback must never silently suppress DivisionByZero");
        drop(ro);
        assert!(
            matches!(
                tight_err,
                Error::DivisionByZero | Error::MemoryBudgetExceeded { .. }
            ),
            "[{label}] expected DivisionByZero or MemoryBudgetExceeded, got {tight_err:?}"
        );
        assert_eq!(tight_pool.used(), 0);

        // Positive check: pure-infallible leading conjunct + large uncorrelated IN still spills
        // cleanly via semi-join under the same tight pool.
        let in_ok_sql = "SELECT id FROM t_in WHERE t_in.x >= 0 AND coalesce(t_in.tag, '') IN (SELECT pad FROM big_u) ORDER BY id";
        let (in_ok_rows, sb, _) = stream_under_pool(&engine, &tight_pool, in_ok_sql);
        assert_eq!(
            in_ok_rows,
            vec![vec![Value::Int32(2)]],
            "[{label}] pure-infallible IN-to-semi spill must still succeed"
        );
        assert!(
            sb > 0,
            "[{label}] expected wide IN-to-semi fallback to spill under tight pool"
        );
        assert_eq!(tight_pool.used(), 0);

        // 5. `split_correlated` must isolate an INNER JOIN with a correlated/lazy ON predicate
        //    before any subsequent fan-out join so volatile expressions execute once, not once per
        //    trailing join match.
        execute_sql(&engine, "CREATE SEQUENCE split_inner_seq START 1").unwrap();
        let split_rows = query_rows(
            &engine,
            "SELECT t.id, w.v \
             FROM t \
             INNER JOIN u ON (u.id = t.id AND (SELECT nextval('split_inner_seq')) = 1) \
             LEFT JOIN w ON w.id = u.id \
             ORDER BY w.v",
        );
        assert_eq!(
            split_rows,
            vec![
                vec![Value::Int32(1), Value::Int32(10)],
                vec![Value::Int32(1), Value::Int32(20)],
                vec![Value::Int32(1), Value::Int32(30)],
            ],
            "[{label}] INNER JOIN volatile ON must evaluate before LEFT JOIN fan-out"
        );
        assert_eq!(
            query_rows(&engine, "SELECT nextval('split_inner_seq')"),
            vec![vec![Value::Int64(3)]],
            "[{label}] volatile ON predicate must execute once per INNER JOIN pair (2 pairs), not per fan-out row (4 rows)"
        );

        assert_no_query_spill_files(
            &vfs,
            "filter_null_bool_correlated_group_by_and_subquery_reorder_guards",
        );
    }
}

fn run_metered_batch_builder_suite(label: &str, suffix: &str) {
    let vfs = Arc::new(SimVfs::new(0x9C07_0001));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).expect("create engine");

    execute_sql(
        &engine,
        &format!(
            "CREATE TABLE wide (id INT PRIMARY KEY, k INT NOT NULL, k2 INT NOT NULL, tag TEXT NOT NULL, pad TEXT NOT NULL){suffix}"
        ),
    )
    .expect("create wide");
    execute_sql(
        &engine,
        &format!(
            "CREATE TABLE skew_l (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL){suffix}"
        ),
    )
    .expect("create skew_l");
    execute_sql(
        &engine,
        &format!(
            "CREATE TABLE skew_r (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL){suffix}"
        ),
    )
    .expect("create skew_r");

    let pad_w = "w".repeat(200);
    let wide_vals: Vec<String> = (0..1200_i64)
        .map(|i| {
            let k = i % 240;
            let k2 = (i * 3) % 40;
            let tag = format!("tag-{:03}", i % 60);
            format!("({i}, {k}, {k2}, '{tag}', 'p{i:04}-{pad_w}')")
        })
        .collect();
    insert_chunked(&engine, "wide", &wide_vals);

    // Skewed single-key tables with wide payloads to force ChunkedBnlPart + chunk halving.
    let pad_s = "s".repeat(2048);
    let skew_l_vals: Vec<String> = (0..90_i64)
        .map(|i| format!("({i}, 7, 'SL-{i:03}-{pad_s}')"))
        .collect();
    let skew_r_vals: Vec<String> = (0..90_i64)
        .map(|i| format!("({i}, 7, 'SR-{i:03}-{pad_s}')"))
        .collect();
    insert_chunked(&engine, "skew_l", &skew_l_vals);
    insert_chunked(&engine, "skew_r", &skew_r_vals);

    let tight_pool = QueryMemoryPool::new(256 * 1024);

    // 1. SpilledDistinctIter + DenseSeen / DictCache metering with wide rows under tight pool.
    for sql in [
        "SELECT DISTINCT k, tag, pad FROM wide",
        "SELECT DISTINCT k FROM wide",
        "SELECT DISTINCT tag FROM wide",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, _, _) = stream_under_pool(&engine, &tight_pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "[{label}] DISTINCT mismatch on {sql}");
    }

    // 2. Multi-blocking-arm INTERSECT / EXCEPT / UNION lazy arm opening + MeteredBatchBuilder.
    for sql in [
        "(SELECT k, pad FROM wide WHERE id < 950 ORDER BY pad DESC) INTERSECT (SELECT k, pad FROM wide WHERE id >= 250 ORDER BY pad DESC)",
        "(SELECT k, pad FROM wide WHERE id < 950) EXCEPT (SELECT k, pad FROM wide WHERE id >= 600)",
        "(SELECT k, pad FROM wide WHERE id < 850) INTERSECT ALL (SELECT k, pad FROM wide WHERE id >= 250)",
        "(SELECT k, pad FROM wide WHERE id < 800 ORDER BY pad DESC) UNION (SELECT k, pad FROM wide WHERE id >= 400 ORDER BY pad DESC)",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, _, _) = stream_under_pool(&engine, &tight_pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "[{label}] set-op mismatch on {sql}");
    }

    // 3. Aggregator dense caches (Int, Dict, IntDict, IntInt) + FinishedGroupsIter + SortedAggIter.
    for sql in [
        "SELECT k, COUNT(*), MIN(pad) FROM wide GROUP BY k",
        "SELECT tag, COUNT(*), MAX(pad) FROM wide GROUP BY tag",
        "SELECT k, tag, COUNT(*) FROM wide GROUP BY k, tag",
        "SELECT k, k2, COUNT(*) FROM wide GROUP BY k, k2",
        "SELECT k, COUNT(DISTINCT pad), STRING_AGG(DISTINCT tag, ',') FROM wide GROUP BY k",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, _, _) = stream_under_pool(&engine, &tight_pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "[{label}] aggregate mismatch on {sql}");
    }

    // 4. Skewed single-key join exercising ChunkedBnlPart + chunk halving + MeteredBatchBuilder.
    for sql in [
        "SELECT l.id, r.id FROM skew_l l INNER JOIN skew_r r ON l.k = r.k WHERE l.id < 20 AND r.id < 20",
        "SELECT COUNT(*) FROM skew_l l LEFT JOIN skew_r r ON l.k = r.k AND l.id = r.id",
        "SELECT COUNT(*) FROM skew_l l FULL JOIN skew_r r ON l.k = r.k AND l.id = r.id",
    ] {
        let mut expected = query_rows(&engine, sql);
        let (mut got, _, _) = stream_under_pool(&engine, &tight_pool, sql);
        sort_rows_canonical(&mut expected);
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "[{label}] skewed BNL join mismatch on {sql}");
    }

    // 5. Mid-stream cancellation across SortedRowIter::InMemory, SortedSetOpIter, SpilledDistinctIter.
    let large_pool = QueryMemoryPool::new(16 * 1024 * 1024);
    for (pool_ref, sql) in [
        (
            &large_pool,
            "SELECT id, pad FROM wide ORDER BY pad DESC, id ASC",
        ),
        (
            &tight_pool,
            "SELECT id, pad FROM wide ORDER BY pad DESC, id ASC",
        ),
        (
            &tight_pool,
            "(SELECT id, pad FROM wide WHERE id < 1100) INTERSECT (SELECT id, pad FROM wide WHERE id >= 100)",
        ),
        (&tight_pool, "SELECT DISTINCT id, pad FROM wide"),
    ] {
        let prep = prepare_sql(sql).expect("prepare cancel query");
        let cancel = Arc::new(AtomicBool::new(false));
        let st = Arc::new(
            Statement::new()
                .with_cancel_flag(Arc::clone(&cancel))
                .metered(Some(pool_ref)),
        );
        let cancelled_once = AtomicBool::new(false);
        let ro = engine.begin_read_only();
        let err = st
            .run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if matches!(item, StreamItem::Batch(_))
                        && !cancelled_once.swap(true, Ordering::SeqCst)
                    {
                        cancel.store(true, Ordering::SeqCst);
                    }
                    Ok(())
                })
            })
            .expect_err("mid-stream cancel must abort query");
        drop(ro);
        assert!(
            matches!(err, Error::QueryCancelled { .. }),
            "[{label}] expected QueryCancelled on {sql}, got {err:?}"
        );
        assert_eq!(
            pool_ref.used(),
            0,
            "[{label}] pool leaked after cancel on {sql}"
        );
    }

    assert_no_query_spill_files(&vfs, label);
}

#[test]
fn metered_batch_builder_lazy_set_op_bnl_halving_and_cancel_row() {
    run_metered_batch_builder_suite("row", "");
}

#[test]
fn metered_batch_builder_lazy_set_op_bnl_halving_and_cancel_column() {
    run_metered_batch_builder_suite("column", " WITH (storage = 'column')");
}

#[test]
fn auxiliary_collection_metering_zero_drift_and_tight_budget() {
    let vfs = Arc::new(SimVfs::new(0x50B0_9501));
    let engine = Engine::create(vfs, EngineConfig::default()).expect("create engine");
    let big_pool = Arc::new(QueryMemoryPool::new(16 * 1024 * 1024));

    // 1. SparseGroups::Zero / One / Two / Many (`finish_sparse_columns`) zero drift & tight pool.
    execute_sql(
        &engine,
        "CREATE TABLE sp (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, a BIGINT NOT NULL, b BIGINT NOT NULL, c BIGINT NOT NULL)",
    )
    .expect("create sp");
    // Spread keys > MAX_SPAN so kernel transitions to SparseGroups across all 4 variants.
    let sp_rows: Vec<String> = (0..600_i64)
        .map(|i| {
            let k = (i % 120) * 100_000;
            format!("({i}, {k}, {}, {}, {})", i + 1, i * 2, i * 3)
        })
        .collect();
    insert_chunked(&engine, "sp", &sp_rows);

    for sql in [
        "SELECT k, COUNT(*) FROM sp GROUP BY k ORDER BY k",
        "SELECT k, SUM(a) FROM sp GROUP BY k ORDER BY k",
        "SELECT k, SUM(a), SUM(b) FROM sp GROUP BY k ORDER BY k",
        "SELECT k, SUM(a), SUM(b), SUM(c) FROM sp GROUP BY k ORDER BY k",
    ] {
        let (want, _, _) = stream_under_pool(&engine, &big_pool, sql);
        assert_eq!(want.len(), 120);
        assert_eq!(big_pool.used(), 0, "big_pool drift on `{sql}`");

        let tight = Arc::new(QueryMemoryPool::new(96 * 1024));
        let (got, _, _) = stream_under_pool(&engine, &tight, sql);
        assert_eq!(got, want, "sparse mismatch on `{sql}`");
        assert_eq!(tight.used(), 0, "tight_pool drift on `{sql}`");
    }

    // 2. Read::Rows (`RowIds` backed by `TrackedVec<RowId>`) via JSON bitmap index:
    //    succeeds with zero drift on normal pool and fails cleanly with zero drift on tiny pool.
    execute_sql(
        &engine,
        "CREATE TABLE jdocs (id INT PRIMARY KEY, doc JSON NOT NULL)",
    )
    .expect("create jdocs");
    execute_sql(
        &engine,
        "CREATE INDEX jdocs_jbm ON jdocs USING BITMAP (doc)",
    )
    .expect("create json index");
    let j_rows: Vec<String> = (0..2_000_i64)
        .map(|i| {
            let bucket = if i % 10 == 0 { "hot" } else { "cold" };
            format!(r#"({i}, '{{"bucket":"{bucket}","n":{i}}}')"#)
        })
        .collect();
    insert_chunked(&engine, "jdocs", &j_rows);
    let j_sql = "SELECT id FROM jdocs WHERE doc->>'bucket' = 'hot' ORDER BY id";
    let explain = execute_sql(&engine, &format!("EXPLAIN {j_sql}")).expect("explain j_sql");
    let explain_txt = format!("{explain:?}");
    assert!(
        explain_txt.contains("JsonBitmapScan"),
        "expected JsonBitmapScan plan for selective JSON predicate, got {explain_txt}"
    );
    let (j_want, _, _) = stream_under_pool(&engine, &big_pool, j_sql);
    assert_eq!(j_want.len(), 200);
    assert_eq!(big_pool.used(), 0, "big_pool drift on JSON Read::Rows");

    let tiny_rows_pool = QueryMemoryPool::new(512);
    let prep_j = prepare_sql(j_sql).expect("prepare j_sql");
    let st_j = Arc::new(Statement::new().metered(Some(&tiny_rows_pool)));
    // Exhaust per-statement `FREE_BYTES` (256 KiB) so the 200-row `RowIds` (`TrackedVec<RowId>`)
    // allocation hits `tiny_rows_pool` directly through `Statement::tracked_resources()`.
    rizzdb_core::ctx::Resources::reserve(st_j.as_ref(), 256 * 1024).expect("drain free allowance");
    let ro_j = engine.begin_read_only();
    let j_err = st_j
        .run(&ro_j, || prep_j.stream_query(&ro_j, &[], |_| Ok(())))
        .expect_err("tiny pool must reject 200-row JSON candidate RowIds");
    drop(ro_j);
    rizzdb_core::ctx::Resources::release(st_j.as_ref(), 256 * 1024);
    assert!(
        matches!(j_err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded for Read::Rows, got {j_err:?}"
    );
    assert_eq!(
        tiny_rows_pool.used(),
        0,
        "tiny pool leaked after Read::Rows OOM"
    );

    // 3. Memo::In (`InValueSet`) sizing & zero drift under tight pool.
    execute_sql(
        &engine,
        "CREATE TABLE outer_t (id INT PRIMARY KEY, g INT NOT NULL, v TEXT NOT NULL)",
    )
    .expect("create outer_t");
    execute_sql(
        &engine,
        "CREATE TABLE inner_t (id INT PRIMARY KEY, g INT NOT NULL, v TEXT NOT NULL)",
    )
    .expect("create inner_t");
    let pad = "p".repeat(128);
    let o_rows: Vec<String> = (0..40_i64)
        .map(|i| format!("({i}, {}, '{pad}-{}')", i % 4, i % 10))
        .collect();
    let i_rows: Vec<String> = (0..120_i64)
        .map(|i| format!("({i}, {}, '{pad}-{}')", i % 4, i % 30))
        .collect();
    insert_chunked(&engine, "outer_t", &o_rows);
    insert_chunked(&engine, "inner_t", &i_rows);

    let in_sql = "SELECT o.id FROM outer_t o WHERE o.v IN (SELECT i.v FROM inner_t i WHERE i.g = o.g) ORDER BY o.id";
    let (in_want, _, _) = stream_under_pool(&engine, &big_pool, in_sql);
    assert_eq!(in_want.len(), 40);
    assert_eq!(big_pool.used(), 0, "big_pool drift on Memo::In");
    let tight_in = Arc::new(QueryMemoryPool::new(128 * 1024));
    let (in_got, _, _) = stream_under_pool(&engine, &tight_in, in_sql);
    assert_eq!(in_got, in_want);
    assert_eq!(tight_in.used(), 0, "tight_in drift on Memo::In");

    // 4. `fk.rs` auxiliary lookup sets metered under tight pool (ON UPDATE CASCADE + ON DELETE CASCADE)
    //    with exact zero drift on both OOM and normal completion.
    execute_sql(
        &engine,
        "CREATE TABLE fk_p (id INT PRIMARY KEY, k TEXT UNIQUE NOT NULL)",
    )
    .expect("create fk_p");
    execute_sql(
        &engine,
        "CREATE TABLE fk_c (id INT PRIMARY KEY, pk TEXT REFERENCES fk_p(k) ON DELETE CASCADE ON UPDATE CASCADE)",
    )
    .expect("create fk_c");
    let fk_pad = "k".repeat(256);
    let p_rows: Vec<String> = (0..60_i64)
        .map(|i| format!("({i}, '{fk_pad}-{i:03}')"))
        .collect();
    let c_rows: Vec<String> = (0..60_i64)
        .map(|i| format!("({i}, '{fk_pad}-{i:03}')"))
        .collect();
    insert_chunked(&engine, "fk_p", &p_rows);
    insert_chunked(&engine, "fk_c", &c_rows);

    let tiny_fk_pool = QueryMemoryPool::new(4 * 1024);
    let prep_del = prepare_sql("DELETE FROM fk_p").expect("prepare fk delete");
    let st_del = Arc::new(Statement::new().metered(Some(&tiny_fk_pool)));
    rizzdb_core::ctx::Resources::reserve(st_del.as_ref(), 256 * 1024)
        .expect("drain free allowance");
    let mut rw = engine.begin();
    let fk_err = {
        let _guard = st_del.enter(&rw).expect("enter");
        prep_del
            .execute_in_txn(&mut rw, &[])
            .and_then(|_| st_del.finish())
            .expect_err("tiny pool must reject unmetered FK cascade lookup map")
    };
    drop(rw);
    rizzdb_core::ctx::Resources::release(st_del.as_ref(), 256 * 1024);
    assert!(
        matches!(fk_err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded for FK delete cascade, got {fk_err:?}"
    );
    assert_eq!(
        tiny_fk_pool.used(),
        0,
        "tiny_fk_pool leaked after FK cascade OOM"
    );

    let normal_fk_pool = QueryMemoryPool::new(4 * 1024 * 1024);
    let prep_upd = prepare_sql("UPDATE fk_p SET k = k || '-u' WHERE id < 20").expect("prep upd");
    let st_upd = Arc::new(Statement::new().metered(Some(&normal_fk_pool)));
    let mut rw2 = engine.begin();
    {
        let _guard = st_upd.enter(&rw2).expect("enter");
        prep_upd
            .execute_in_txn(&mut rw2, &[])
            .expect("fk update cascade");
        st_upd.finish().expect("finish fk update");
    }
    rw2.commit().expect("commit fk update");
    assert_eq!(
        normal_fk_pool.used(),
        0,
        "normal_fk_pool leaked after FK update cascade"
    );

    // 5. `ordered.rs::index_read_row_ids` ReadBudget::shrink on shadowed/deleted rows inside a txn.
    execute_sql(
        &engine,
        "CREATE TABLE idx_sh (id INT PRIMARY KEY, k INT NOT NULL, v INT NOT NULL)",
    )
    .expect("create idx_sh");
    execute_sql(&engine, "CREATE INDEX idx_sh_k ON idx_sh (k)").expect("create idx_sh_k");
    let sh_rows: Vec<String> = (0..400_i64).map(|i| format!("({i}, 1, {i})")).collect();
    insert_chunked(&engine, "idx_sh", &sh_rows);

    let sh_pool = QueryMemoryPool::new(64 * 1024);
    let mut tx = engine.begin();
    // Delete most rows inside the uncommitted txn so index_read_row_ids filters them out and
    // shrinks its ReadBudget reservation on every chunk.
    prepare_sql("DELETE FROM idx_sh WHERE id >= 20")
        .expect("prep del")
        .execute_in_txn(&mut tx, &[])
        .expect("delete in txn");
    let prep_sh = prepare_sql("SELECT id FROM idx_sh WHERE k = 1 ORDER BY id").expect("prep sh");
    let st_sh = Arc::new(Statement::new().metered(Some(&sh_pool)));
    let mut seen = 0usize;
    st_sh
        .run(&tx, || {
            prep_sh.stream_query(&tx, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    seen += b.len();
                }
                Ok(())
            })
        })
        .expect("shadowed index scan under tight pool");
    drop(tx);
    assert_eq!(seen, 20);
    assert_eq!(
        sh_pool.used(),
        0,
        "sh_pool leaked after shadowed index scan"
    );
}

fn run_volatile_join_spill_and_srf_dedup(mode: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(0x3917));
    let engine = Engine::create(
        vfs.clone(),
        EngineConfig {
            row_storage: mode,
            ..Default::default()
        },
    )
    .expect("create engine");

    execute_sql(
        &engine,
        "CREATE TABLE vj_a (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL)",
    )
    .expect("create vj_a");
    execute_sql(
        &engine,
        "CREATE TABLE vj_b (id INT PRIMARY KEY, k INT NOT NULL, pad TEXT NOT NULL)",
    )
    .expect("create vj_b");
    let pad = "v".repeat(600);
    let a_vals: Vec<String> = (1..=300)
        .map(|i| format!("({i}, {}, 'a{i:03}-{pad}')", i % 75))
        .collect();
    let b_vals: Vec<String> = (1..=300)
        .map(|i| format!("({i}, {}, 'b{i:03}-{pad}')", i % 75))
        .collect();
    insert_chunked(&engine, "vj_a", &a_vals);
    insert_chunked(&engine, "vj_b", &b_vals);
    execute_sql(&engine, "CREATE SEQUENCE vj_seq_b").expect("seq b");
    execute_sql(&engine, "CREATE SEQUENCE vj_seq_a").expect("seq a");
    execute_sql(&engine, "CREATE SEQUENCE vj_seq_srf").expect("seq srf");

    let stream_strict = |pool: &Arc<QueryMemoryPool>, sql: &str| -> (Vec<Vec<Value>>, u64) {
        let prep = prepare_sql(sql).expect("prepare");
        let st = Arc::new(
            Statement::new()
                .metered(Some(pool))
                .without_free_allowance(),
        );
        let ro = engine.begin_read_only();
        let mut rows = Vec::new();
        let (res, prof) = capture(|| {
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(b) = item {
                        for i in 0..b.len() {
                            rows.push(b.columns().iter().map(|c| c.get(i)).collect());
                        }
                    }
                    Ok(())
                })
            })
        });
        drop(ro);
        res.unwrap_or_else(|e| panic!("stream failed for {sql}: {e}"));
        assert_eq!(pool.used(), 0, "pool leaked bytes on {sql}");
        (rows, prof.counter(Counter::SpillBytes))
    };

    // 1. Volatile build leaf: exact `nextval` count (300) and exact row parity across
    //    unlimited memory, generous 256 MiB pool (must stay in-memory with 0 spill), and
    //    tight 160 KiB pool (must hybrid-spill in a single pass with zero re-execution).
    let build_vol_sql = "SELECT a.id, b.seq_val \
                         FROM vj_a a \
                         JOIN (SELECT id, k, pad, nextval('vj_seq_b') AS seq_val FROM vj_b) b \
                           ON a.k = b.k \
                         ORDER BY a.id, b.seq_val";
    execute_sql(&engine, "SELECT setval('vj_seq_b', 1, false)").expect("reset seq b");
    let expected_build = query_rows(&engine, build_vol_sql);
    let next_after_unlim = query_rows(&engine, "SELECT nextval('vj_seq_b')");
    assert_eq!(
        next_after_unlim,
        vec![vec![Value::Int64(301)]],
        "unlimited volatile build leaf must advance sequence strictly 300 times"
    );

    let generous = QueryMemoryPool::new(256 * 1024 * 1024);
    execute_sql(&engine, "SELECT setval('vj_seq_b', 1, false)").expect("reset seq b");
    let (gen_rows, gen_spill) = stream_strict(&generous, build_vol_sql);
    assert_eq!(
        gen_spill, 0,
        "generous pool must stay in-memory with 0 spill"
    );
    assert_eq!(gen_rows, expected_build);
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vj_seq_b')"),
        vec![vec![Value::Int64(301)]],
        "generous volatile build leaf must advance sequence strictly 300 times"
    );

    let tight = QueryMemoryPool::new(160 * 1024);
    execute_sql(&engine, "SELECT setval('vj_seq_b', 1, false)").expect("reset seq b");
    let (spilled_rows, spill_bytes) = stream_strict(&tight, build_vol_sql);
    assert!(
        spill_bytes > 0,
        "tight 160 KiB pool must force hybrid Grace hash spill"
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vj_seq_b')"),
        vec![vec![Value::Int64(301)]],
        "spilled volatile build leaf must advance sequence strictly once (300), never 2x/3x"
    );
    assert_eq!(spilled_rows, expected_build);

    // 2. Volatile probe leaf: exact `nextval` count (300) and row parity under forced spill.
    let probe_vol_sql = "SELECT a.seq_val, b.id \
                         FROM (SELECT id, k, pad, nextval('vj_seq_a') AS seq_val FROM vj_a) a \
                         JOIN vj_b b ON a.k = b.k \
                         ORDER BY a.seq_val, b.id";
    execute_sql(&engine, "SELECT setval('vj_seq_a', 1, false)").expect("reset seq a");
    let expected_probe = query_rows(&engine, probe_vol_sql);
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vj_seq_a')"),
        vec![vec![Value::Int64(301)]]
    );

    execute_sql(&engine, "SELECT setval('vj_seq_a', 1, false)").expect("reset seq a");
    let (spilled_probe, probe_spill_bytes) = stream_strict(&tight, probe_vol_sql);
    assert!(
        probe_spill_bytes > 0,
        "tight 160 KiB pool must spill volatile-probe join"
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vj_seq_a')"),
        vec![vec![Value::Int64(301)]],
        "spilled volatile probe leaf must advance sequence strictly once (300)"
    );
    assert_eq!(spilled_probe, expected_probe);

    // 3. Identical-looking SRFs with volatile arguments must not be deduplicated in ProjectSet.
    execute_sql(&engine, "SELECT setval('vj_seq_srf', 1, false)").expect("reset srf seq");
    let srf_rows = query_rows(
        &engine,
        "SELECT generate_series(1, nextval('vj_seq_srf')), \
                generate_series(1, nextval('vj_seq_srf'))",
    );
    assert_eq!(
        srf_rows,
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Null, Value::Int64(2)],
        ],
        "volatile SRF arguments must evaluate independently instead of being deduplicated"
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vj_seq_srf')"),
        vec![vec![Value::Int64(3)]]
    );

    // 4. Unified `rizzdb_sql::VOLATILE_FUNC_NAMES` / `is_volatile_func` covers all volatile
    //    functions (including `clock_timestamp` and `timeofday`), and `random()`/`gen_random_uuid()`
    //    execute cleanly across aggregate spill and `ORDER BY ... LIMIT` paths.
    for name in [
        "nextval",
        "setval",
        "currval",
        "lastval",
        "random",
        "gen_random_uuid",
        "clock_timestamp",
        "timeofday",
    ] {
        assert!(
            rizzdb_sql::is_volatile_func(name),
            "expected {name} to be classified volatile"
        );
    }
    let (agg_ct, _) = stream_strict(
        &tight,
        "SELECT k, COUNT(gen_random_uuid()) FROM vj_a GROUP BY k",
    );
    assert_eq!(agg_ct.len(), 75);
    let topn_uuid = query_rows(
        &engine,
        "SELECT id, gen_random_uuid() FROM vj_a ORDER BY id LIMIT 5",
    );
    assert_eq!(topn_uuid.len(), 5);
    assert_no_query_spill_files(&vfs, "volatile_join_spill_and_srf_dedup");
}

#[test]
fn volatile_join_spill_and_srf_dedup_evaluate_strictly_once_row() {
    run_volatile_join_spill_and_srf_dedup(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn volatile_join_spill_and_srf_dedup_evaluate_strictly_once_column() {
    run_volatile_join_spill_and_srf_dedup(rizzdb_txn::RowStorage::Column);
}

fn run_blind_audit_exec_p1_fixes(mode: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(0x6117));
    let engine = Engine::create(
        vfs.clone(),
        EngineConfig {
            row_storage: mode,
            ..Default::default()
        },
    )
    .expect("create engine");

    // 1. `SelectPlan::calls` includes `LIMIT` / `OFFSET` expressions, and `Window::calls`
    //    includes `WindowFrameBound` expressions, so catalog functions like `nextval()` work.
    execute_sql(
        &engine,
        "CREATE TABLE p1_t (id INT PRIMARY KEY, x INT NOT NULL)",
    )
    .expect("t");
    execute_sql(
        &engine,
        "INSERT INTO p1_t VALUES (1, 10), (2, 20), (3, 30), (4, 40), (5, 50)",
    )
    .expect("ins");
    execute_sql(&engine, "CREATE SEQUENCE p1_lim_seq").expect("seq lim");
    execute_sql(&engine, "CREATE SEQUENCE p1_win_seq").expect("seq win");

    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM p1_t ORDER BY id LIMIT nextval('p1_lim_seq') + 1",
        ),
        vec![vec![Value::Int32(1)], vec![Value::Int32(2)]],
        "LIMIT nextval() must route catalog_funcs via SelectPlan::calls"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM p1_t ORDER BY id LIMIT 2 OFFSET nextval('p1_lim_seq') - 1",
        ),
        vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
        "OFFSET nextval() must route catalog_funcs via SelectPlan::calls"
    );
    let win_frame_rows = query_rows(
        &engine,
        "SELECT id, SUM(x) OVER (ORDER BY id ROWS BETWEEN nextval('p1_win_seq') PRECEDING AND CURRENT ROW) \
         FROM p1_t ORDER BY id",
    );
    assert_eq!(win_frame_rows.len(), 5);

    // 2. Volatile `ON` join predicate must NOT be extracted as a hash-join equijoin key, so
    //    tight-memory Grace spill evaluates `nextval()` the exact same number of times as
    //    unlimited memory (no extra re-evaluation across partitioning/build/probe).
    execute_sql(
        &engine,
        "CREATE TABLE p1_ja (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .expect("ja");
    execute_sql(
        &engine,
        "CREATE TABLE p1_jb (id INT PRIMARY KEY, pad TEXT NOT NULL)",
    )
    .expect("jb");
    let jpad = "j".repeat(4000);
    let ja_vals: Vec<String> = (1..=30).map(|i| format!("({i}, '{jpad}')")).collect();
    let jb_vals: Vec<String> = (1..=30).map(|i| format!("({i}, '{jpad}')")).collect();
    insert_chunked(&engine, "p1_ja", &ja_vals);
    insert_chunked(&engine, "p1_jb", &jb_vals);
    execute_sql(&engine, "CREATE SEQUENCE p1_on_seq").expect("seq on");

    let vol_on_sql = "SELECT COUNT(*) FROM p1_ja a JOIN p1_jb b \
                      ON a.id = b.id + (nextval('p1_on_seq') * 0)";
    execute_sql(&engine, "SELECT setval('p1_on_seq', 1, false)").expect("reset");
    let expected_on = query_rows(&engine, vol_on_sql);
    let unlim_next = query_rows(&engine, "SELECT nextval('p1_on_seq')");
    assert_eq!(expected_on, vec![vec![Value::Int64(30)]]);

    let tight_join = QueryMemoryPool::new(128 * 1024);
    execute_sql(&engine, "SELECT setval('p1_on_seq', 1, false)").expect("reset");
    let prep_on = prepare_sql(vol_on_sql).expect("prep on");
    let st_on = Arc::new(
        Statement::new()
            .metered(Some(&tight_join))
            .without_free_allowance(),
    );
    let ro = engine.begin_read_only();
    let mut got_on: Vec<Vec<Value>> = Vec::new();
    st_on
        .run(&ro, || {
            prep_on.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        got_on.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("volatile ON join under tight pool");
    drop(ro);
    assert_eq!(got_on, expected_on);
    assert_eq!(
        query_rows(&engine, "SELECT nextval('p1_on_seq')"),
        unlim_next,
        "volatile ON predicate must evaluate exact same count under spill as unlimited memory"
    );
    assert_eq!(tight_join.used(), 0);

    // 3. `FinishedGroupsIter` must transfer `_held` to `MeteredBatchBuilder` as groups emit so
    //    a single wide group occupying >50% of `QueryMemoryPool` succeeds without spurious OOM.
    execute_sql(
        &engine,
        "CREATE TABLE p1_agg (id INT PRIMARY KEY, k INT NOT NULL, v TEXT NOT NULL)",
    )
    .expect("agg");
    let v_chunk = "a".repeat(1600);
    let agg_vals: Vec<String> = (1..=90).map(|i| format!("({i}, 1, '{v_chunk}')")).collect();
    insert_chunked(&engine, "p1_agg", &agg_vals);
    let agg_pool = QueryMemoryPool::new(256 * 1024);
    let prep_agg =
        prepare_sql("SELECT k, length(STRING_AGG(v, ',')) FROM p1_agg GROUP BY k").expect("prep");
    let st_agg = Arc::new(
        Statement::new()
            .metered(Some(&agg_pool))
            .without_free_allowance(),
    );
    let ro = engine.begin_read_only();
    let mut agg_out: Vec<Vec<Value>> = Vec::new();
    st_agg
        .run(&ro, || {
            prep_agg.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        agg_out.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("wide single-group STRING_AGG (>50% of pool) must not double-count on emit");
    drop(ro);
    assert_eq!(
        agg_out,
        vec![vec![Value::Int32(1), Value::Int64(90 * 1600 + 89)]]
    );
    assert_eq!(agg_pool.used(), 0);

    // 4. `WindowSpecStream::load_next_partition` wraps `eval_partition_in_mem` in
    //    `SpeculativeGuard` so hard scalar reservations (`REPEAT`) fall back cleanly to spilled
    //    window evaluation instead of latching `exceeded`.
    execute_sql(
        &engine,
        "CREATE TABLE p1_win (id INT PRIMARY KEY, p INT NOT NULL, pad TEXT NOT NULL)",
    )
    .expect("win");
    let wpad = "w".repeat(1500);
    let win_vals: Vec<String> = (1..=40).map(|i| format!("({i}, 1, '{wpad}')")).collect();
    insert_chunked(&engine, "p1_win", &win_vals);
    let win_sql = "SELECT id, SUM(LENGTH(REPEAT('a', 60000))) OVER (PARTITION BY p ORDER BY id) \
                   FROM p1_win ORDER BY id";
    let expected_win = query_rows(&engine, win_sql);
    let win_pool = QueryMemoryPool::new(144 * 1024);
    let prep_win = prepare_sql(win_sql).expect("prep win");
    let st_win = Arc::new(
        Statement::new()
            .metered(Some(&win_pool))
            .without_free_allowance(),
    );
    let ro = engine.begin_read_only();
    let mut got_win: Vec<Vec<Value>> = Vec::new();
    st_win
        .run(&ro, || {
            prep_win.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        got_win.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("window eval_partition_in_mem scalar OOM must fall back via SpeculativeGuard");
    drop(ro);
    assert_eq!(got_win, expected_win);
    assert_eq!(win_pool.used(), 0);

    // 5. Inner non-invertible window fold loops must poll cooperative cancellation inside wide
    //    frames (`ROWS BETWEEN 500 PRECEDING AND 500 FOLLOWING`).
    execute_sql(
        &engine,
        "CREATE TABLE p1_wcan (id INT PRIMARY KEY, x DOUBLE PRECISION NOT NULL)",
    )
    .expect("wcan");
    let wcan_vals: Vec<String> = (1..=600).map(|i| format!("({i}, {i}.5)")).collect();
    insert_chunked(&engine, "p1_wcan", &wcan_vals);
    let can_pool = QueryMemoryPool::new(4 * 1024 * 1024);
    let prep_wcan = prepare_sql(
        "SELECT id, SUM(x) OVER (ORDER BY id ROWS BETWEEN 500 PRECEDING AND 500 FOLLOWING) \
         FROM p1_wcan",
    )
    .expect("prep wcan");
    let st_wcan = Arc::new(
        Statement::new()
            .metered(Some(&can_pool))
            .with_cancel_on_index(200),
    );
    let ro = engine.begin_read_only();
    let cancel_err = st_wcan
        .run(&ro, || prep_wcan.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("wide non-invertible window fold must cancel cooperatively");
    drop(ro);
    assert!(
        matches!(cancel_err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {cancel_err:?}"
    );
    assert_eq!(can_pool.used(), 0);

    // 6. Wide-row recursive `UNION` CTE under a tight 128 KiB `without_free_allowance()` pool
    //    must spill `out` and finish `cand_sorter` on disk before running `seen_sorter`.
    let rec_pool = QueryMemoryPool::new(128 * 1024);
    let rec_sql = "WITH RECURSIVE r(n, s) AS ( \
                       SELECT 1, repeat('r', 20000) \
                       UNION \
                       SELECT n + 1, s FROM r WHERE n < 12 \
                   ) SELECT n, length(s) FROM r ORDER BY n";
    let expected_rec = query_rows(&engine, rec_sql);
    let prep_rec = prepare_sql(rec_sql).expect("prep rec");
    let st_rec = Arc::new(
        Statement::new()
            .metered(Some(&rec_pool))
            .without_free_allowance(),
    );
    let ro = engine.begin_read_only();
    let mut got_rec: Vec<Vec<Value>> = Vec::new();
    st_rec
        .run(&ro, || {
            prep_rec.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        got_rec.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("wide recursive UNION under tight pool must finish cand_sorter on disk");
    drop(ro);
    assert_eq!(got_rec, expected_rec);
    assert_eq!(rec_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "blind_audit_exec_p1_fixes");
}

#[test]
fn blind_audit_exec_p1_fixes_row() {
    run_blind_audit_exec_p1_fixes(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn blind_audit_exec_p1_fixes_column() {
    run_blind_audit_exec_p1_fixes(rizzdb_txn::RowStorage::Column);
}

fn run_volatile_join_pushdown_and_recursive_seen_spill(mode: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(0x06c1));
    let engine = Engine::create(
        vfs.clone(),
        EngineConfig {
            row_storage: mode,
            ..Default::default()
        },
    )
    .expect("create engine");

    // 1. Volatile `ON` predicate must never push down into the right leaf build plan.
    execute_sql(&engine, "CREATE SEQUENCE vp_on_seq").expect("seq");
    execute_sql(
        &engine,
        "CREATE TABLE vp_a (pk INT PRIMARY KEY, id INT NOT NULL)",
    )
    .expect("a");
    execute_sql(
        &engine,
        "CREATE TABLE vp_b (pk INT PRIMARY KEY, id INT NOT NULL)",
    )
    .expect("b");
    execute_sql(&engine, "INSERT INTO vp_a VALUES (1, 1), (2, 1), (3, 1)").expect("ins a");
    execute_sql(&engine, "INSERT INTO vp_b VALUES (1, 1)").expect("ins b");
    let left_rows = query_rows(
        &engine,
        "SELECT a.id, b.id FROM vp_a a LEFT JOIN vp_b b \
         ON a.id = b.id AND b.id = nextval('vp_on_seq') ORDER BY a.pk",
    );
    assert_eq!(
        left_rows,
        vec![
            vec![Value::Int32(1), Value::Int32(1)],
            vec![Value::Int32(1), Value::Null],
            vec![Value::Int32(1), Value::Null],
        ],
        "volatile ON conjunct must evaluate per candidate pair, not once on leaf b"
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vp_on_seq')"),
        vec![vec![Value::Int64(4)]]
    );

    // Empty left side with 5 right rows must advance volatile ON sequence 0 times.
    execute_sql(
        &engine,
        "CREATE TABLE vp_empty (pk INT PRIMARY KEY, id INT NOT NULL)",
    )
    .expect("empty");
    execute_sql(
        &engine,
        "INSERT INTO vp_b VALUES (2, 1), (3, 1), (4, 1), (5, 1)",
    )
    .expect("ins b2");
    execute_sql(&engine, "SELECT setval('vp_on_seq', 1, false)").expect("reset");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id, b.id FROM vp_empty a LEFT JOIN vp_b b \
             ON a.id = b.id AND b.id = nextval('vp_on_seq')",
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vp_on_seq')"),
        vec![vec![Value::Int64(1)]],
        "empty left join must not evaluate volatile ON conjunct on right rows"
    );

    // 2. Volatile `WHERE` predicate must never push down below an INNER JOIN.
    execute_sql(&engine, "CREATE SEQUENCE vp_wh_seq").expect("wh seq");
    execute_sql(
        &engine,
        "CREATE TABLE vp_wa (pk INT PRIMARY KEY, id INT NOT NULL)",
    )
    .expect("wa");
    execute_sql(
        &engine,
        "CREATE TABLE vp_wb (pk INT PRIMARY KEY, id INT NOT NULL)",
    )
    .expect("wb");
    execute_sql(&engine, "INSERT INTO vp_wa VALUES (1, 1)").expect("ins wa");
    execute_sql(&engine, "INSERT INTO vp_wb VALUES (1, 1), (2, 1), (3, 1)").expect("ins wb");
    let where_rows = query_rows(
        &engine,
        "SELECT a.id, b.id FROM vp_wa a INNER JOIN vp_wb b ON a.id = b.id \
         WHERE a.id = nextval('vp_wh_seq')",
    );
    assert_eq!(
        where_rows,
        vec![vec![Value::Int32(1), Value::Int32(1)]],
        "volatile WHERE conjunct must evaluate per joined row, not once on leaf a"
    );
    assert_eq!(
        query_rows(&engine, "SELECT nextval('vp_wh_seq')"),
        vec![vec![Value::Int64(4)]]
    );

    // 3. Spilled recursive `UNION` with 16 KiB wide rows under a tight 128 KiB
    //    `without_free_allowance()` pool must finish `seen_sorter` on disk and preserve
    //    `raw_overflow` headroom so `MeteredBatchBuilder` never trips spurious OOM.
    let rec_pool = QueryMemoryPool::new(128 * 1024);
    let rec_sql = "WITH RECURSIVE r(id, pad) AS ( \
                       SELECT 1, repeat('a', 16384) \
                       UNION \
                       SELECT id + 1, repeat('b', 16384) FROM r WHERE id < 20 \
                   ) SELECT count(*) FROM r";
    let prep_rec = prepare_sql(rec_sql).expect("prep rec");
    let st_rec = Arc::new(
        Statement::new()
            .metered(Some(&rec_pool))
            .without_free_allowance(),
    );
    let ro = engine.begin_read_only();
    let mut got_rec: Vec<Vec<Value>> = Vec::new();
    st_rec
        .run(&ro, || {
            prep_rec.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        got_rec.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("recursive UNION 16 KiB wide rows under 128 KiB pool must succeed");
    drop(ro);
    assert_eq!(got_rec, vec![vec![Value::Int64(20)]]);
    assert_eq!(rec_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "volatile_join_pushdown_and_recursive_seen_spill");
}

#[test]
fn volatile_join_pushdown_and_recursive_seen_spill_row() {
    run_volatile_join_pushdown_and_recursive_seen_spill(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn volatile_join_pushdown_and_recursive_seen_spill_column() {
    run_volatile_join_pushdown_and_recursive_seen_spill(rizzdb_txn::RowStorage::Column);
}

fn run_recursive_merge_cancel_and_with_subqueries_scan_numbering(storage: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(0x5F31_0001u64.wrapping_add(storage as u64)));
    let mut cfg = EngineConfig {
        row_storage: storage,
        ..Default::default()
    };
    cfg.lsm.memory_budget = 8 * 1024 * 1024;
    let engine = Engine::create(vfs.clone(), cfg).expect("create");

    // 1. Spilled recursive UNION CTE with >300 seen rows in sorted `seen_spill` must poll
    //    cooperative cancellation inside `merge_spilled_recursive_step`'s `seen_it` advance loop.
    let rec_pool = QueryMemoryPool::new(64 * 1024);
    let rec_sql = "WITH RECURSIVE r(id, pad) AS ( \
                       SELECT 1, repeat('a', 512) \
                       UNION \
                       SELECT id + 1, repeat('b', 512) FROM r WHERE id < 320 \
                   ) SELECT count(*) FROM r";
    let prep_rec = prepare_sql(rec_sql).expect("prep rec");
    let st_probe = Arc::new(
        Statement::new()
            .metered(Some(&rec_pool))
            .without_free_allowance()
            .with_cancel_on_index(u64::MAX),
    );
    let ro = engine.begin_read_only();
    let mut got_rec: Vec<Vec<Value>> = Vec::new();
    st_probe
        .run(&ro, || {
            prep_rec.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(b) = item {
                    for i in 0..b.len() {
                        got_rec.push(b.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .expect("baseline recursive CTE must succeed");
    let total_checks = st_probe.cancel_failpoint_seen();
    drop(ro);
    assert_eq!(got_rec, vec![vec![Value::Int64(320)]]);
    assert!(
        total_checks > 320,
        "expected merge_spilled_recursive_step seen-set advance loop to poll check_cancel (got {total_checks})"
    );
    assert_eq!(rec_pool.used(), 0);

    // Firing cancel mid-way through the spilled merge must return QueryCancelled with 0 leaks.
    let st_cancel = Arc::new(
        Statement::new()
            .metered(Some(&rec_pool))
            .without_free_allowance()
            .with_cancel_on_index(total_checks / 2),
    );
    let ro = engine.begin_read_only();
    let err = st_cancel
        .run(&ro, || prep_rec.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("mid-merge cancel must fail");
    drop(ro);
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
    assert_eq!(rec_pool.used(), 0);
    assert_no_query_spill_files(&vfs, "recursive_merge_cancel");

    // 2. `WithSubqueries` must number outer `probe` scans (EXPLAIN + dynamic execution) so both
    //    parameterized range pushdown (`$1`) and `TextFilter::statement` cancellation stay wired.
    execute_sql(
        &engine,
        "CREATE TABLE ws_t (id BIGINT PRIMARY KEY, txt TEXT NOT NULL)",
    )
    .expect("ws_t");
    let long_a = "a".repeat(2000);
    let vals: Vec<String> = (1..=40)
        .map(|i| format!("({i}, '{long_a}{i:03}')"))
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO ws_t VALUES {}", vals.join(", ")),
    )
    .expect("ins");

    let prep_explain = prepare_sql(
        "EXPLAIN SELECT id FROM ws_t WHERE id = $1 AND id > (SELECT MIN(id) - 1 FROM ws_t)",
    )
    .expect("prep explain");
    let rizzdb_query::SqlResult::Explain(explain) = prep_explain
        .execute(&engine, &[Value::Int64(17)])
        .expect("explain WithSubqueries")
    else {
        panic!("expected EXPLAIN result");
    };
    assert!(
        explain.contains("Index")
            || explain.contains("Point")
            || explain.contains("Range")
            || explain.contains("pk"),
        "expected parameterized PK pushdown in WithSubqueries EXPLAIN, got:\n{explain}"
    );
    let ro = engine.begin_read_only();
    let prep_param =
        prepare_sql("SELECT id FROM ws_t WHERE id = $1 AND id > (SELECT MIN(id) - 1 FROM ws_t)")
            .expect("prep param");
    let mut got_param: Vec<Vec<Value>> = Vec::new();
    prep_param
        .stream_query(&ro, &[Value::Int64(17)], |item| {
            if let StreamItem::Batch(b) = item {
                for i in 0..b.len() {
                    got_param.push(b.columns().iter().map(|c| c.get(i)).collect());
                }
            }
            Ok(())
        })
        .expect("run param");
    drop(ro);
    assert_eq!(got_param, vec![vec![Value::Int64(17)]]);

    // Outer `LIKE` predicate on `WithSubqueries` must cancel inside `TextFilter` via `statement`.
    let prep_like = prepare_sql(
        "SELECT id FROM ws_t WHERE txt LIKE '%a%a%a%a%a%z' AND id > (SELECT MIN(id) - 1 FROM ws_t)",
    )
    .expect("prep like");
    let st_like_probe = Arc::new(Statement::new().with_cancel_on_index(u64::MAX));
    let ro = engine.begin_read_only();
    st_like_probe
        .run(&ro, || prep_like.stream_query(&ro, &[], |_| Ok(())))
        .expect("like baseline");
    let like_checks = st_like_probe.cancel_failpoint_seen();
    drop(ro);
    assert!(
        like_checks > 100,
        "expected TextFilter cancellation checks on outer WithSubqueries probe scan (got {like_checks})"
    );
}

#[test]
fn recursive_merge_cancel_and_with_subqueries_scan_numbering_row() {
    run_recursive_merge_cancel_and_with_subqueries_scan_numbering(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn recursive_merge_cancel_and_with_subqueries_scan_numbering_column() {
    run_recursive_merge_cancel_and_with_subqueries_scan_numbering(rizzdb_txn::RowStorage::Column);
}

fn run_ordered_string_agg_and_array_agg_finish_headroom(storage: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(5409_u64.wrapping_add(storage as u64)));
    let cfg = EngineConfig {
        row_storage: storage,
        ..Default::default()
    };
    let engine = Engine::create(vfs.clone(), cfg).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE agg_fin (id BIGINT PRIMARY KEY, grp INT NOT NULL, body TEXT NOT NULL)",
    )
    .expect("create agg_fin");

    // 720 rows across 6 groups with wide payloads (~420 B/row, ~300 KiB raw payload, ~900 KiB
    // with DISTINCT + ORDER BY keys). Sweeping tight query budgets without free allowance hits:
    //  1) in-memory `FinishedGroupsIter` right at the budget edge (relying on `prepare_finish`
    //     releasing dead DISTINCT/ORDER BY keys and exact per-group reservation release), and
    //  2) spill fallback triggered by `max_group_finish_extra` for non-DISTINCT ordered aggs
    //     whose cheap INT sort keys free far less than `finish()`'s output buffer charge.
    let pad = "p".repeat(400);
    let vals: Vec<String> = (0..720_i64)
        .map(|i| {
            let grp = i % 6;
            let body = format!("b{:03}-{pad}", i % 180);
            format!("({i}, {grp}, '{body}')")
        })
        .collect();
    insert_chunked(&engine, "agg_fin", &vals);

    let queries = [
        "SELECT grp, STRING_AGG(DISTINCT body, '|' ORDER BY body) FROM agg_fin GROUP BY grp",
        "SELECT grp, STRING_AGG(body, '|' ORDER BY id) FROM agg_fin GROUP BY grp",
        "SELECT grp, ARRAY_AGG(DISTINCT body ORDER BY body) FROM agg_fin GROUP BY grp",
        "SELECT grp, ARRAY_AGG(body ORDER BY id) FROM agg_fin GROUP BY grp",
    ];

    // Sweep from tight budgets (forcing spill / re-partition) up through the exact in-memory
    // accumulation boundary where `FinishedGroupsIter` runs without spilling.
    let budgets = [256 * 1024, 384 * 1024, 448 * 1024, 512 * 1024, 640 * 1024];

    for sql in queries {
        let mut expected = query_rows(&engine, sql);
        sort_rows_canonical(&mut expected);
        let prep = prepare_sql(sql).expect("prepare");
        for &budget in &budgets {
            let pool = QueryMemoryPool::new(budget);
            let st = Arc::new(
                Statement::new()
                    .metered(Some(&pool))
                    .without_free_allowance(),
            );
            let ro = engine.begin_read_only();
            let mut got = Vec::new();
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(batch) = item {
                        for i in 0..batch.len() {
                            got.push(batch.columns().iter().map(|c| c.get(i)).collect());
                        }
                    }
                    Ok(())
                })
            })
            .unwrap_or_else(|e| panic!("storage={storage:?} budget={budget} failed on {sql}: {e}"));
            drop(ro);
            assert_eq!(
                pool.used(),
                0,
                "pool leaked bytes on storage={storage:?} budget={budget} {sql}"
            );
            sort_rows_canonical(&mut got);
            assert_eq!(
                got, expected,
                "storage={storage:?} budget={budget} mismatch on {sql}"
            );
            assert_no_query_spill_files(&vfs, &format!("{storage:?}:{budget}:{sql}"));
        }
    }
}

#[test]
fn ordered_string_agg_and_array_agg_finish_headroom_and_pre_free_row() {
    run_ordered_string_agg_and_array_agg_finish_headroom(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn ordered_string_agg_and_array_agg_finish_headroom_and_pre_free_column() {
    run_ordered_string_agg_and_array_agg_finish_headroom(rizzdb_txn::RowStorage::Column);
}

fn run_wide_computed_projection_chunks_under_tight_budget(storage: rizzdb_txn::RowStorage) {
    let vfs = Arc::new(SimVfs::new(5509_u64.wrapping_add(storage as u64)));
    let cfg = EngineConfig {
        row_storage: storage,
        ..Default::default()
    };
    let engine = Engine::create(vfs.clone(), cfg).expect("create engine");
    execute_sql(
        &engine,
        "CREATE TABLE wide_proj (id BIGINT PRIMARY KEY, grp INT NOT NULL)",
    )
    .expect("create wide_proj");
    execute_sql(&engine, "CREATE SEQUENCE wide_proj_seq").expect("create seq");
    let vals: Vec<String> = (1..=64_i64).map(|i| format!("({i}, {})", i % 4)).collect();
    insert_chunked(&engine, "wide_proj", &vals);

    // 64 rows × 20 KiB = 1.28 MiB >> 96 KiB pool, while each individual row fits easily.
    let tight_budget = 96 * 1024;
    let queries = [
        "SELECT id, repeat('w', 20000) FROM wide_proj",
        "SELECT id, repeat('w', 20000) FROM wide_proj ORDER BY id",
        "SELECT DISTINCT grp, repeat('w', 20000) FROM wide_proj",
        "SELECT id + 1, CASE WHEN id % 2 = 0 THEN repeat('a', 20000) ELSE repeat('b', 20000) END FROM wide_proj",
    ];
    for sql in queries {
        let mut expected = query_rows(&engine, sql);
        sort_rows_canonical(&mut expected);
        let pool = QueryMemoryPool::new(tight_budget);
        let st = Arc::new(
            Statement::new()
                .metered(Some(&pool))
                .without_free_allowance(),
        );
        let prep = prepare_sql(sql).expect("prepare");
        let ro = engine.begin_read_only();
        let mut got = Vec::new();
        let mut batches = 0usize;
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    batches += 1;
                    for i in 0..batch.len() {
                        got.push(batch.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("storage={storage:?} failed on {sql}: {e}"));
        drop(ro);
        assert_eq!(pool.used(), 0, "pool leaked on {storage:?} {sql}");
        if !sql.contains("DISTINCT") {
            assert!(
                batches > 1,
                "expected multiple projected chunks for {storage:?} {sql}, got {batches}"
            );
        }
        sort_rows_canonical(&mut got);
        assert_eq!(got, expected, "storage={storage:?} mismatch on {sql}");
        assert_no_query_spill_files(&vfs, &format!("{storage:?}:{sql}"));
    }

    // Volatile expressions (`nextval`) must be evaluated strictly once per row across chunks.
    let vol_sql = "SELECT id, nextval('wide_proj_seq'), repeat('w', 20000) FROM wide_proj";
    let pool = QueryMemoryPool::new(tight_budget);
    let st = Arc::new(
        Statement::new()
            .metered(Some(&pool))
            .without_free_allowance(),
    );
    let prep = prepare_sql(vol_sql).expect("prepare volatile");
    let ro = engine.begin_read_only();
    let mut seq_vals = Vec::new();
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(batch) = item {
                for i in 0..batch.len() {
                    if let Value::Int64(v) = batch.columns()[1].get(i) {
                        seq_vals.push(v);
                    }
                }
            }
            Ok(())
        })
    })
    .expect("volatile wide projection must succeed");
    drop(ro);
    assert_eq!(pool.used(), 0);
    assert_eq!(
        seq_vals,
        (1..=64_i64).collect::<Vec<_>>(),
        "volatile nextval evaluated more than once across chunk boundaries on {storage:?}"
    );

    // Sudden row-width jump (row 1 tiny, row 2 = 48 KiB) under a 64 KiB pool forces the reactive
    // OOM flush-and-retry path inside `PendingProjection::next_chunk`; `SpeculativeGuard` must
    // keep `Account::exceeded` unlatched so the retry and `Statement::finish()` both succeed.
    let jump_sql =
        "SELECT id, CASE WHEN id % 2 = 1 THEN 'ok' ELSE repeat('w', 48000) END FROM wide_proj";
    let mut expected_jump = query_rows(&engine, jump_sql);
    sort_rows_canonical(&mut expected_jump);
    let jump_pool = QueryMemoryPool::new(64 * 1024);
    let jump_st = Arc::new(
        Statement::new()
            .metered(Some(&jump_pool))
            .without_free_allowance(),
    );
    let prep_jump = prepare_sql(jump_sql).expect("prepare jump");
    let ro = engine.begin_read_only();
    let mut got_jump = Vec::new();
    jump_st
        .run(&ro, || {
            prep_jump.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    for i in 0..batch.len() {
                        got_jump.push(batch.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("storage={storage:?} sudden width jump failed: {e}"));
    drop(ro);
    assert_eq!(jump_pool.used(), 0);
    sort_rows_canonical(&mut got_jump);
    assert_eq!(got_jump, expected_jump);

    // Single row exceeding budget must still fail cleanly with MemoryBudgetExceeded.
    let too_big_sql = "SELECT id, repeat('w', 120000) FROM wide_proj";
    let prep_big = prepare_sql(too_big_sql).expect("prepare too big");
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || prep_big.stream_query(&ro, &[], |_| Ok(())))
        .expect_err("single row exceeding budget must fail");
    drop(ro);
    assert!(
        matches!(err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on {storage:?}, got {err:?}"
    );
    assert_eq!(pool.used(), 0);
    assert_no_query_spill_files(&vfs, &format!("{storage:?}:too_big"));
}

#[test]
fn wide_computed_projection_chunks_under_tight_budget_row() {
    run_wide_computed_projection_chunks_under_tight_budget(rizzdb_txn::RowStorage::Lsm);
}

#[test]
fn wide_computed_projection_chunks_under_tight_budget_column() {
    run_wide_computed_projection_chunks_under_tight_budget(rizzdb_txn::RowStorage::Column);
}
