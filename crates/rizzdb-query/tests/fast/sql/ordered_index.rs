use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

#[test]
fn descending_ordered_index_limit_and_unfiltered_pushdown() {
    let vfs = Arc::new(SimVfs::new(5501));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE items (
            id BIGINT PRIMARY KEY,
            cat BIGINT NOT NULL,
            price BIGINT NOT NULL
        )",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX idx_price ON items (price)").unwrap();
    execute_sql(&engine, "CREATE INDEX idx_cat_price ON items (cat, price)").unwrap();
    wait_ordered_indexes_ready(&engine, "items");

    // Insert 2,000 rows in batches so multiple LSM runs/memtables are exercised, including ties.
    for batch in 0..20 {
        let mut vals = Vec::new();
        for i in 0..100 {
            let id = batch * 100 + i + 1;
            let cat = (id % 4) + 1;
            // Create deliberate ties every 3 rows.
            let price = (id / 3) * 10;
            vals.push(format!("({id}, {cat}, {price})"));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO items VALUES {}", vals.join(", ")),
        )
        .unwrap();
    }

    // 1. Unfiltered ORDER BY price DESC LIMIT 5 must use OrderedIndex idx_price with keep=last(5).
    let plan_text = match execute_sql(
        &engine,
        "EXPLAIN SELECT id, price FROM items ORDER BY price DESC LIMIT 5",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        plan_text.contains("OrderedIndex idx_price") && plan_text.contains("keep=last(5)"),
        "expected OrderedIndex idx_price keep=last(5), got:\n{plan_text}"
    );

    let top5 = query_rows(
        &engine,
        "SELECT id, price FROM items ORDER BY price DESC LIMIT 5",
    );
    assert_eq!(top5.len(), 5);
    // Max id is 2000 -> price = (2000/3)*10 = 6660 (ids 1998, 1999, 2000), then 6650 (1995..1997).
    assert_eq!(top5[0][1], Value::Int64(6660));
    assert_eq!(top5[1][1], Value::Int64(6660));
    assert_eq!(top5[2][1], Value::Int64(6660));
    assert_eq!(top5[3][1], Value::Int64(6650));
    assert_eq!(top5[4][1], Value::Int64(6650));

    // 2. Prefix-filtered WHERE cat = 2 ORDER BY price DESC LIMIT 4 must use idx_cat_price keep=last(4).
    let plan_cat = match execute_sql(
        &engine,
        "EXPLAIN SELECT id, price FROM items WHERE cat = 2 ORDER BY price DESC LIMIT 4",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        plan_cat.contains("OrderedIndex idx_cat_price") && plan_cat.contains("keep=last(4)"),
        "expected OrderedIndex idx_cat_price keep=last(4), got:\n{plan_cat}"
    );

    let cat2_top4 = query_rows(
        &engine,
        "SELECT id, price FROM items WHERE cat = 2 ORDER BY price DESC LIMIT 4",
    );
    // Compare against full scan (via non-indexed expression filter id > 0) to guarantee exact match.
    let cat2_ref = query_rows(
        &engine,
        "SELECT id, price FROM items WHERE cat = 2 AND id > 0 ORDER BY price DESC LIMIT 4",
    );
    assert_eq!(cat2_top4, cat2_ref);

    // 3. Verify uncommitted write-set overlay (insert new max, delete old max) with IndexKeep::Last.
    let mut txn = engine.begin();
    execute_sql_in_txn(&mut txn, "INSERT INTO items VALUES (9999, 2, 99999)").unwrap();
    execute_sql_in_txn(&mut txn, "DELETE FROM items WHERE id = 2000").unwrap();
    match execute_sql_in_txn(
        &mut txn,
        "SELECT id, price FROM items ORDER BY price DESC LIMIT 3",
    )
    .unwrap()
    {
        SqlResult::Query(rs) => {
            let rows = rs.to_rows();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0], vec![Value::Int64(9999), Value::Int64(99999)]);
            // id=2000 deleted, so next two are 6660 (ids 1998 and 1999).
            assert_eq!(rows[1][1], Value::Int64(6660));
            assert_eq!(rows[2][1], Value::Int64(6660));
            assert_ne!(rows[1][0], Value::Int64(2000));
            assert_ne!(rows[2][0], Value::Int64(2000));
        }
        other => panic!("expected Query, got {other:?}"),
    }
    txn.abort();

    // 4. Verify work stays O(LIMIT), not O(table_size): compare ordered_entries_asked delta.
    let before = engine
        .index_stats()
        .ordered_entries_asked
        .load(std::sync::atomic::Ordering::Relaxed);
    let _ = query_rows(
        &engine,
        "SELECT id, price FROM items ORDER BY price DESC LIMIT 5",
    );
    let asked = engine
        .index_stats()
        .ordered_entries_asked
        .load(std::sync::atomic::Ordering::Relaxed)
        - before;
    assert!(
        asked < 64,
        "expected O(LIMIT) ordered_entries_asked (< 64), got {asked}"
    );
}

#[test]
fn ordered_index_early_stop_filter_limit() {
    let vfs = Arc::new(SimVfs::new(59));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            cat BIGINT NOT NULL,
            price BIGINT NOT NULL,
            rating BIGINT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_price ON products USING ORDERED (cat, price, id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_rating ON products USING ORDERED (cat, rating, id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_rating ON products USING ORDERED (rating, id)",
    )
    .unwrap();
    wait_ordered_indexes_ready(&engine, "products");

    let mut txn = engine.begin();
    for id in 1..=1_500i64 {
        let cat = (id % 3) + 1;
        let price = ((id * 37) % 10_000) + 100;
        let rating = (id % 20) + 31;
        execute_sql_in_txn(
            &mut txn,
            &format!("INSERT INTO products VALUES ({id}, {cat}, {price}, {rating})"),
        )
        .unwrap();
    }
    txn.commit().unwrap();

    // 1. Range filter + ORDER BY rating DESC, id DESC LIMIT 5 picks idx_cat_rating and stops early.
    let plan = match execute_sql(
        &engine,
        "EXPLAIN SELECT id, price, rating FROM products \
         WHERE cat = 2 AND price >= 2000 AND price <= 8000 \
         ORDER BY rating DESC, id DESC LIMIT 5",
    )
    .unwrap()
    {
        SqlResult::Explain(s) => s,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        plan.contains("OrderedIndex idx_cat_rating"),
        "expected OrderedIndex idx_cat_rating, got:\n{plan}"
    );

    let before = engine
        .index_stats()
        .ordered_entries_asked
        .load(std::sync::atomic::Ordering::Relaxed);
    let got = query_rows(
        &engine,
        "SELECT id, price, rating FROM products \
         WHERE cat = 2 AND price >= 2000 AND price <= 8000 \
         ORDER BY rating DESC, id DESC LIMIT 5",
    );
    let asked = engine
        .index_stats()
        .ordered_entries_asked
        .load(std::sync::atomic::Ordering::Relaxed)
        - before;
    assert_eq!(got.len(), 5);
    assert!(
        asked < 200,
        "expected early stop (< 200 entries asked out of 500 in cat=2), got {asked}"
    );

    // Cross-check against unfiltered table scan in memory.
    let mut expected: Vec<(i64, i64, i64)> = (1..=1_500i64)
        .map(|id| (id, (id % 3) + 1, ((id * 37) % 10_000) + 100, (id % 20) + 31))
        .filter(|&(_, cat, price, _)| cat == 2 && (2000..=8000).contains(&price))
        .map(|(id, _, price, rating)| (id, price, rating))
        .collect();
    expected.sort_by_key(|&(id, _, rating)| (std::cmp::Reverse(rating), std::cmp::Reverse(id)));
    expected.truncate(5);
    let expected_vals: Vec<Vec<Value>> = expected
        .into_iter()
        .map(|(id, price, rating)| {
            vec![Value::Int64(id), Value::Int64(price), Value::Int64(rating)]
        })
        .collect();
    assert_eq!(got, expected_vals);

    // 2. Ascending direction with residual filter + empty result case.
    let got_asc = query_rows(
        &engine,
        "SELECT id, rating FROM products \
         WHERE price >= 2000 AND price <= 8000 \
         ORDER BY rating ASC, id ASC LIMIT 5",
    );
    assert_eq!(got_asc.len(), 5);
    let empty = query_rows(
        &engine,
        "SELECT id, rating FROM products \
         WHERE cat = 2 AND price >= 999999 \
         ORDER BY rating DESC, id DESC LIMIT 5",
    );
    assert!(empty.is_empty());
}

#[test]
fn mixed_direction_ordered_index_pushdown_ranges_nulls_and_reopen() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(134));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        // Indexed table and unindexed oracle table hold identical data.
        for tbl in ["items", "oracle"] {
            execute_sql(
                &engine,
                &format!(
                    "CREATE TABLE {tbl} (
                        id BIGINT PRIMARY KEY,
                        cat BIGINT NOT NULL,
                        brand TEXT NOT NULL,
                        in_stock BIGINT NOT NULL,
                        rating BIGINT,
                        tag TEXT,
                        sku TEXT NOT NULL
                    ) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
        }
        // Populate first 300 rows BEFORE creating indexes so online backfill is exercised on DESC keys.
        let ro = engine.begin_read_only();
        let tids = [
            ro.table(&rizzdb_core::ObjectName::in_public("items"))
                .unwrap(),
            ro.table(&rizzdb_core::ObjectName::in_public("oracle"))
                .unwrap(),
        ];
        drop(ro);
        let alpha = Value::text("alpha");
        let beta = Value::text("beta");
        let mut txn = engine.begin();
        for id in 1..=300_i64 {
            let cat = id % 3;
            let brand = if id % 2 == 0 {
                alpha.clone()
            } else {
                beta.clone()
            };
            let in_stock = i64::from(id % 5 != 0);
            let rating = if id % 17 == 0 {
                Value::Null
            } else {
                Value::Int64(30 + (id % 11))
            };
            let tag = if id % 13 == 0 {
                Value::Null
            } else {
                Value::text(&format!("t{:02}", id % 20))
            };
            let row = rizzdb_core::Row::new(vec![
                Value::Int64(id),
                Value::Int64(cat),
                brand,
                Value::Int64(in_stock),
                rating,
                tag,
                Value::text(&format!("sku-{id:04}")),
            ]);
            for tid in tids {
                txn.insert(tid, row.clone()).unwrap();
            }
        }
        txn.commit().unwrap();

        // Mixed ASC/DESC ordered index (both explicit USING ORDERED and default form).
        execute_sql(
            &engine,
            "CREATE INDEX idx_cat_mixed ON items USING ORDERED (cat ASC, brand, in_stock, rating DESC, id ASC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_tag_mixed ON items (tag DESC, id ASC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE UNIQUE INDEX idx_uniq_desc ON items (sku DESC)",
        )
        .unwrap();
        for idx_name in ["idx_cat_mixed", "idx_tag_mixed", "idx_uniq_desc"] {
            let idx_id = engine.begin_read_only().index("public", idx_name).unwrap();
            engine
                .wait_index_ready(idx_id, std::time::Duration::from_secs(10))
                .unwrap();
        }

        // Parser rejects ASC/DESC on BITMAP and FULLTEXT indexes.
        assert!(
            execute_sql(
                &engine,
                "CREATE INDEX bad_bm ON items USING BITMAP (cat DESC)"
            )
            .is_err()
        );
        assert!(
            execute_sql(
                &engine,
                "CREATE INDEX bad_ft ON items USING FULLTEXT (brand DESC)"
            )
            .is_err()
        );

        // Populate remaining 300 rows after indexes are ready (live maintenance).
        let mut txn = engine.begin();
        for id in 301..=600_i64 {
            let cat = id % 3;
            let brand = if id % 2 == 0 { "alpha" } else { "beta" };
            let in_stock = i64::from(id % 5 != 0);
            let rating_sql = if id % 17 == 0 {
                "NULL".to_owned()
            } else {
                format!("{}", 30 + (id % 11))
            };
            let tag_sql = if id % 13 == 0 {
                "NULL".to_owned()
            } else {
                format!("'t{:02}'", id % 20)
            };
            for tbl in ["items", "oracle"] {
                execute_sql_in_txn(
                    &mut txn,
                    &format!(
                        "INSERT INTO {tbl} VALUES ({id}, {cat}, '{brand}', {in_stock}, {rating_sql}, {tag_sql}, 'sku-{id:04}')"
                    ),
                )
                .unwrap();
            }
        }
        txn.commit().unwrap();

        // Unique constraint works on a DESC ordered index.
        assert!(
            execute_sql(
                &engine,
                "INSERT INTO items VALUES (9001, 0, 'alpha', 1, 40, 't01', 'sku-0001')"
            )
            .is_err()
        );

        // Apply committed updates and deletes (including NULL <-> non-NULL transitions).
        let mut txn = engine.begin();
        for tbl in ["items", "oracle"] {
            execute_sql_in_txn(
                &mut txn,
                &format!("DELETE FROM {tbl} WHERE id IN (2, 17, 34)"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut txn,
                &format!("UPDATE {tbl} SET rating = 50 WHERE id = 8"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut txn,
                &format!("UPDATE {tbl} SET rating = NULL WHERE id = 14"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut txn,
                &format!("UPDATE {tbl} SET tag = 't99' WHERE id = 13"),
            )
            .unwrap();
        }
        txn.commit().unwrap();

        let explain =
            |e: &Engine, sql: &str| match execute_sql(e, &format!("EXPLAIN {sql}")).unwrap() {
                SqlResult::Explain(s) => s,
                other => panic!("expected Explain, got {other:?}"),
            };

        // 1. Forward mixed-direction pushdown: rating DESC NULLS LAST, id ASC -> keep=first(5)
        //    (matches nullable `rating DESC` index key encoding, ADR-0029).
        let q_fwd = "SELECT id, rating FROM items \
                     WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 \
                     ORDER BY rating DESC NULLS LAST, id ASC LIMIT 5";
        let plan_fwd = explain(&engine, q_fwd);
        assert!(
            plan_fwd.contains("OrderedIndex idx_cat_mixed") && plan_fwd.contains("keep=first(5)"),
            "storage={storage}: expected idx_cat_mixed keep=first(5), got:\n{plan_fwd}"
        );

        // 2. Exact reverse mixed-direction pushdown: rating ASC NULLS FIRST, id DESC -> keep=last(5).
        let q_rev = "SELECT id, rating FROM items \
                     WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 \
                     ORDER BY rating ASC NULLS FIRST, id DESC LIMIT 5";
        let plan_rev = explain(&engine, q_rev);
        assert!(
            plan_rev.contains("OrderedIndex idx_cat_mixed") && plan_rev.contains("keep=last(5)"),
            "storage={storage}: expected idx_cat_mixed keep=last(5), got:\n{plan_rev}"
        );

        // 3. Mismatched direction: rating DESC, id DESC -> keep=all (must NOT falsely push down).
        let q_mis = "SELECT id, rating FROM items \
                     WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 \
                     ORDER BY rating DESC, id DESC LIMIT 5";
        let plan_mis = explain(&engine, q_mis);
        assert!(
            plan_mis.contains("keep=all"),
            "storage={storage}: mismatched order must use keep=all, got:\n{plan_mis}"
        );

        // 4. O(LIMIT) work check on forward and reverse mixed-direction queries.
        for q in [q_fwd, q_rev] {
            let before = engine
                .index_stats()
                .ordered_entries_asked
                .load(std::sync::atomic::Ordering::Relaxed);
            let _ = query_rows(&engine, q);
            let asked = engine
                .index_stats()
                .ordered_entries_asked
                .load(std::sync::atomic::Ordering::Relaxed)
                - before;
            assert!(
                asked < 32,
                "storage={storage}: expected O(LIMIT) entries (< 32) for {q}, got {asked}"
            );
        }

        // 5. Differential checks against unindexed oracle across ranges, NULLs, ties, and text DESC.
        let queries = [
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 ORDER BY rating DESC, id ASC LIMIT 5",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 ORDER BY rating ASC, id DESC LIMIT 5",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 ORDER BY rating DESC, id DESC LIMIT 5",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 ORDER BY rating ASC, id ASC LIMIT 5",
            // Range predicates on nullable DESC column (NULLs must be excluded by SQL semantics).
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 AND rating >= 35 AND rating <= 39 ORDER BY rating DESC, id ASC LIMIT 7",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 AND rating > 35 AND rating < 39 ORDER BY rating ASC, id DESC LIMIT 7",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 AND rating <= 33 ORDER BY rating DESC, id ASC",
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 AND rating >= 39 ORDER BY rating ASC, id DESC",
            // Unfiltered text DESC + id ASC (including NULLs: NULLS LAST in DESC, NULLS FIRST in ASC).
            "SELECT id, tag FROM TBL ORDER BY tag DESC, id ASC LIMIT 12",
            "SELECT id, tag FROM TBL ORDER BY tag ASC, id DESC LIMIT 12",
            "SELECT id, tag FROM TBL WHERE tag >= 't05' AND tag < 't12' ORDER BY tag DESC, id ASC LIMIT 10",
            "SELECT id, tag FROM TBL WHERE tag > 't05' AND tag <= 't12' ORDER BY tag ASC, id DESC LIMIT 10",
            // Residual filter with mixed-direction early-stop.
            "SELECT id, rating FROM TBL WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 AND id > 100 ORDER BY rating DESC, id ASC LIMIT 6",
        ];
        let verify_all = |e: &Engine, phase: &str| {
            for q in queries {
                let got = query_rows(e, &q.replace("TBL", "items"));
                let expected = query_rows(e, &q.replace("TBL", "oracle"));
                assert_eq!(
                    got, expected,
                    "storage={storage} phase={phase}: mismatch on query:\n{q}"
                );
            }
        };
        verify_all(&engine, "before-reopen");

        // 6. Uncommitted write-set overlay (insert new top, delete existing top).
        let mut txn = engine.begin();
        for tbl in ["items", "oracle"] {
            execute_sql_in_txn(
                &mut txn,
                &format!("INSERT INTO {tbl} VALUES (999, 2, 'alpha', 1, 99, 't99', 'sku-0999')"),
            )
            .unwrap();
            execute_sql_in_txn(&mut txn, &format!("DELETE FROM {tbl} WHERE id = 8")).unwrap();
        }
        for q in [q_fwd, q_rev] {
            let SqlResult::Query(got) = execute_sql_in_txn(&mut txn, q).unwrap() else {
                panic!("expected query");
            };
            let SqlResult::Query(exp) =
                execute_sql_in_txn(&mut txn, &q.replace("items", "oracle")).unwrap()
            else {
                panic!("expected query");
            };
            assert_eq!(got.to_rows(), exp.to_rows(), "storage={storage} overlay");
        }
        txn.abort();

        // 7. Reopen from WAL / checkpoint: tag-4 DESC metadata must round-trip cleanly.
        drop(engine);
        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        let plan_after = explain(&reopened, q_fwd);
        assert!(
            plan_after.contains("OrderedIndex idx_cat_mixed")
                && plan_after.contains("keep=first(5)"),
            "storage={storage}: after reopen expected idx_cat_mixed keep=first(5), got:\n{plan_after}"
        );
        verify_all(&reopened, "after-reopen");
    }
}

#[test]
fn leading_in_list_on_ordered_index_sql_and_cost_rule() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(9701)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE ev (id BIGINT PRIMARY KEY, dim BIGINT NOT NULL, region TEXT NOT NULL, ts BIGINT NOT NULL, amt BIGINT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        // Insert 5,000 rows across 10 dim values (500 rows per dim; 90% = 4,500 > 4,096
        // RANGE_ESTIMATE_MIN_ENTRIES even under RIZZDB_LSM_TINY=1), then build indexes and
        // checkpoint so run metadata exists.
        let tid = e
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("ev"))
            .unwrap();
        let eu = Value::text("eu");
        let us = Value::text("us");
        let mut tx = e.begin();
        for i in 1..=5_000i64 {
            let dim = (i % 10) + 1;
            let reg = if i % 2 == 0 { eu.clone() } else { us.clone() };
            let ts = (i * 7919) % 100_000;
            let amt = (i * 31) % 1000;
            tx.insert(
                tid,
                rizzdb_core::Row::new(vec![
                    Value::Int64(i),
                    Value::Int64(dim),
                    reg,
                    Value::Int64(ts),
                    Value::Int64(amt),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        execute_sql(&e, "CREATE INDEX idx_dim_ts ON ev (dim, ts DESC)").unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_dim_reg_ts ON ev (dim, region, ts DESC)",
        )
        .unwrap();
        let ro = e.begin_read_only();
        let wait_ids: Vec<_> = ["idx_dim_ts", "idx_dim_reg_ts"]
            .into_iter()
            .map(|n| ro.index("public", n).expect("index"))
            .collect();
        drop(ro);
        for id in wait_ids {
            e.wait_index_ready(id, std::time::Duration::from_secs(10))
                .unwrap();
        }
        e.checkpoint_flushing().unwrap();

        // 1. Leading IN + ORDER BY ts DESC LIMIT 5 picks OrderedIndexIn with keep=first(5) (DESC column!).
        let q1 = "SELECT id, dim, ts FROM ev WHERE dim IN (2, 5, 8) ORDER BY ts DESC LIMIT 5";
        let SqlResult::Explain(p1) = execute_sql(&e, &format!("EXPLAIN {q1}")).unwrap() else {
            panic!("expected EXPLAIN");
        };
        assert!(
            p1.contains("OrderedIndexIn idx_dim_ts")
                && p1.contains("keep=first(5)")
                && !p1.contains("Filter"),
            "storage={storage}: unexpected plan for q1:\n{p1}"
        );
        // The same rows as the query with no index to read (`dim + 0` matches none).
        let ro = e.begin_read_only();
        let checked = |sql: &str, max_fetched: usize, what: &str| {
            let (auto, stats) = rizzdb_query::execute_sql_query_with_stats(&ro, sql).unwrap();
            let unindexed = sql.replace("WHERE dim IN", "WHERE dim + 0 IN");
            let scan = rizzdb_query::execute_sql_query(&ro, &unindexed).unwrap();
            assert_eq!(auto.to_rows(), scan.to_rows(), "storage={storage} {what}");
            assert!(
                stats.rows_fetched <= max_fetched,
                "storage={storage}: {what} fetched {}",
                stats.rows_fetched
            );
        };
        checked(q1, 30, "q1: bounded per-range fetch");

        // 2. Leading IN + ORDER BY dim DESC, ts DESC LIMIT 5: at most five rows per value.
        checked(
            "SELECT id, dim, ts FROM ev WHERE dim IN (2, 5, 8) ORDER BY dim DESC, ts DESC LIMIT 5",
            15,
            "q2: five rows per range at most",
        );

        // 3. Composite prefix (dim IN + region = 'eu' + ts range) picks idx_dim_reg_ts with zero residual.
        let q3 = "SELECT id, ts FROM ev WHERE dim IN (1, 4) AND region = 'eu' AND ts >= 50000 ORDER BY ts DESC LIMIT 5";
        let SqlResult::Explain(p3) = execute_sql(&e, &format!("EXPLAIN {q3}")).unwrap() else {
            panic!("expected EXPLAIN");
        };
        assert!(
            p3.contains("OrderedIndexIn idx_dim_reg_ts")
                && p3.contains("keep=first(5)")
                && !p3.contains("Filter"),
            "storage={storage}: unexpected plan for q3:\n{p3}"
        );

        // 4. Cost rule over the sum of ranges: an unbounded IN list matching 90% of rows
        // (9 of 10 dim values = 1,800 of 2,000 rows) falls back to full scan instead of OrderedIndexIn.
        let q_wide = "SELECT COUNT(*), SUM(amt) FROM ev WHERE dim IN (1, 2, 3, 4, 5, 6, 7, 8, 9)";
        let SqlResult::Explain(p_wide) = execute_sql(&e, &format!("EXPLAIN {q_wide}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            !p_wide.contains("OrderedIndexIn"),
            "storage={storage}: wide 90% unbounded IN should prefer full scan, got:\n{p_wide}"
        );
    }
}

/// Single-cursor `index_range_count` answers ungrouped `COUNT(*)` over `OrderedIndex` and
/// `OrderedIndexIn` without fetching rows (including write-set overlay and `LIMIT 0`), while the
/// calibrated unbounded ordered-index cost model switches column-primary wide counts to
/// `TableColumnsScan` and keeps row-primary counts on `OrderedIndex`.
#[test]
fn slow_ordered_index_single_cursor_count_and_cost_crossover() {
    for storage in ["column", "row"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(9791)),
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Lsm,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE inv (id BIGINT PRIMARY KEY, stock BIGINT NOT NULL, price BIGINT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_inv_stock ON inv USING ORDERED (stock, id)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&e, "inv");
        // 25,000 rows: stock in 0..1000 uniformly (25 rows per stock value).
        for base in (1..=25_000_i64).step_by(1_000) {
            let vals: Vec<String> = (base..base + 1_000)
                .map(|i| format!("({i}, {}, {})", (i - 1) % 1000, 100 + (i % 500)))
                .collect();
            execute_sql(&e, &format!("INSERT INTO inv VALUES {}", vals.join(", "))).unwrap();
        }
        e.checkpoint_flushing().unwrap();
        let tid = e
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("inv"))
            .unwrap();
        e.lsm_compact_all(tid).unwrap();

        // 1. Narrow range (stock < 20 -> 500 rows): uses OrderedIndex and counts directly with
        //    zero RowsFetched on both storage modes.
        let narrow_sql = "SELECT COUNT(*) FROM inv WHERE stock < 20";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {narrow_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("OrderedIndex idx_inv_stock"),
            "storage={storage}: expected narrow OrderedIndex count:\n{plan}"
        );
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, narrow_sql));
        assert_eq!(rows, vec![vec![Value::Int64(500)]]);
        assert_eq!(
            prof.counter(rizzdb_core::profile::Counter::RowsFetched),
            0,
            "storage={storage}: single-cursor index_range_count must not fetch rows"
        );
        assert_eq!(
            prof.counter(rizzdb_core::profile::Counter::OrderedEntries),
            500
        );

        // 2. OrderedIndexIn COUNT(*) (`IN (...)`) also uses index_range_count with 0 RowsFetched.
        let in_sql = "SELECT COUNT(*) FROM inv WHERE stock IN (5, 10, 15)";
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, in_sql));
        assert_eq!(rows, vec![vec![Value::Int64(75)]]);
        assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 0);

        // 3. LIMIT 0 and empty range edge cases.
        assert!(query_rows(&e, "SELECT COUNT(*) FROM inv WHERE stock < 20 LIMIT 0").is_empty());
        assert_eq!(
            query_rows(&e, "SELECT COUNT(*) FROM inv WHERE stock < 0"),
            vec![vec![Value::Int64(0)]]
        );

        // 4. Uncommitted write-set overlay (insert in/out, delete in, update into/out of range).
        let mut tx = e.begin();
        // Delete id = 1 (stock = 0, inside stock < 20) -> -1
        rizzdb_query::execute_sql_in_txn(&mut tx, "DELETE FROM inv WHERE id = 1").unwrap();
        // Update id = 2 (stock = 1 -> 500, leaves stock < 20) -> -1
        rizzdb_query::execute_sql_in_txn(&mut tx, "UPDATE inv SET stock = 500 WHERE id = 2")
            .unwrap();
        // Update id = 100 (stock = 99 -> 3, enters stock < 20) -> +1
        rizzdb_query::execute_sql_in_txn(&mut tx, "UPDATE inv SET stock = 3 WHERE id = 100")
            .unwrap();
        // Insert two new rows: one in range (stock = 7) and one out of range (stock = 777) -> +1
        rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "INSERT INTO inv VALUES (30001, 7, 10), (30002, 777, 10)",
        )
        .unwrap();
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_in_txn(&mut tx, narrow_sql).unwrap()
        else {
            panic!("expected query");
        };
        // 500 - 1 - 1 + 1 + 1 = 500
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(500)]]);
        let SqlResult::Query(rs) =
            rizzdb_query::execute_sql_in_txn(&mut tx, "SELECT COUNT(*) FROM inv WHERE stock = 7")
                .unwrap()
        else {
            panic!("expected query");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(26)]]);
        drop(tx);

        // 5. Calibrated cost crossover at 25% selectivity (6,250 of 25,000 rows, above
        //    RANGE_ESTIMATE_MIN_ENTRIES = 4096):
        //    - Column-primary COUNT(*) chooses TableColumnsScan (crossover ~5.5%).
        //    - Row-primary COUNT(*) chooses OrderedIndex (crossover ~61%) with 0 RowsFetched.
        //    - Row-primary SUM(price) chooses TableColumnsScan (1-col fetch crossover ~11%).
        let wide_cnt_sql = "SELECT COUNT(*) FROM inv WHERE stock < 250";
        let SqlResult::Explain(wide_plan) =
            execute_sql(&e, &format!("EXPLAIN {wide_cnt_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, wide_cnt_sql));
        assert_eq!(rows, vec![vec![Value::Int64(6_250)]]);
        if storage == "column" {
            assert!(
                wide_plan.contains("TableColumnsScan inv"),
                "column-primary 25% COUNT(*) should choose TableColumnsScan:\n{wide_plan}"
            );
        } else {
            assert!(
                wide_plan.contains("OrderedIndex idx_inv_stock"),
                "row-primary 25% COUNT(*) should keep OrderedIndex:\n{wide_plan}"
            );
            assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 0);
        }

        let wide_sum_sql = "SELECT SUM(price) FROM inv WHERE stock < 250";
        let SqlResult::Explain(sum_plan) =
            execute_sql(&e, &format!("EXPLAIN {wide_sum_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            sum_plan.contains("TableColumnsScan inv"),
            "storage={storage}: 25% SUM(price) should choose TableColumnsScan:\n{sum_plan}"
        );
    }
}

#[test]
fn composite_keyset_or_bounds_on_ordered_indexes_and_primary_keys() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(9740 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE ledger (
                    id BIGINT PRIMARY KEY,
                    cat BIGINT NOT NULL,
                    stock BIGINT NOT NULL,
                    score BIGINT NOT NULL,
                    opt_a BIGINT,
                    opt_b BIGINT
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ledger_stock ON ledger (stock, id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ledger_score_mixed ON ledger (score DESC, id ASC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ledger_cat_score ON ledger (cat, score DESC, id ASC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ledger_opt ON ledger (opt_a, opt_b)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "ledger");

        let n = 2_000i64;
        let mut tx = engine.begin();
        for i in 1..=n {
            let cat = i % 4;
            let stock = (i - 1) / 20; // 0..99, 20 rows per stock level
            let score = (i * 17) % 100;
            let opt_a = if i % 11 == 0 {
                "NULL".to_owned()
            } else {
                (i % 20).to_string()
            };
            let opt_b = if i % 7 == 0 {
                "NULL".to_owned()
            } else {
                i.to_string()
            };
            execute_sql_in_txn(
                &mut tx,
                &format!(
                    "INSERT INTO ledger VALUES ({i}, {cat}, {stock}, {score}, {opt_a}, {opt_b})"
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        engine.checkpoint_flushing().unwrap();

        let rtx = engine.begin();
        let ord_asked = || {
            engine
                .index_stats()
                .ordered_entries_asked
                .load(std::sync::atomic::Ordering::Relaxed)
        };

        // 1. Backward keyset cursor near the start of `(stock, id)`: previously scanned all 2,000
        //    entries; now seeks directly below `(0, 15)` and reads only the matching prefix.
        let before_q = "SELECT id, stock FROM ledger \
                        WHERE (stock < 0 OR (stock = 0 AND id < 15)) \
                        ORDER BY stock DESC, id DESC LIMIT 5";
        let ord0 = ord_asked();
        let (before_rs, before_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, before_q).unwrap();
        let ord_before = ord_asked() - ord0;
        assert!(
            before_stats.plan.contains("OrderedIndex idx_ledger_stock"),
            "[{storage}] expected idx_ledger_stock, got: {}",
            before_stats.plan
        );
        assert!(
            ord_before <= 64,
            "[{storage}] expected bounded ordered entries for before cursor, got {ord_before}"
        );
        assert!(
            before_stats.rows_fetched <= 16,
            "[{storage}] expected bounded fetch for before cursor, got {}",
            before_stats.rows_fetched
        );
        assert_eq!(
            before_rs.to_rows(),
            vec![
                vec![Value::Int64(14), Value::Int64(0)],
                vec![Value::Int64(13), Value::Int64(0)],
                vec![Value::Int64(12), Value::Int64(0)],
                vec![Value::Int64(11), Value::Int64(0)],
                vec![Value::Int64(10), Value::Int64(0)],
            ]
        );

        // Empty backward cursor before the very first row `(0, 1)`.
        let empty_q = "SELECT id, stock FROM ledger \
                       WHERE (stock < 0 OR (stock = 0 AND id < 1)) \
                       ORDER BY stock DESC, id DESC LIMIT 5";
        let ord0 = ord_asked();
        let (empty_rs, empty_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, empty_q).unwrap();
        let ord_empty = ord_asked() - ord0;
        assert_eq!(empty_rs.row_count(), 0);
        assert_eq!(empty_stats.rows_fetched, 0);
        assert!(
            ord_empty <= 64,
            "[{storage}] expected at most one chunk (<= 64) for empty keyset range, got {ord_empty}"
        );

        // 2. Forward keyset cursor deep into `(stock, id)` (stock = 80, id = 1610).
        let after_q = "SELECT id, stock FROM ledger \
                       WHERE (stock > 80 OR (stock = 80 AND id > 1610)) \
                       ORDER BY stock ASC, id ASC LIMIT 5";
        let ord0 = ord_asked();
        let (after_rs, after_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, after_q).unwrap();
        let ord_after = ord_asked() - ord0;
        assert!(
            after_stats.plan.contains("OrderedIndex idx_ledger_stock"),
            "[{storage}] expected idx_ledger_stock, got: {}",
            after_stats.plan
        );
        assert!(
            ord_after <= 64,
            "[{storage}] expected bounded ordered entries for after cursor, got {ord_after}"
        );
        assert!(
            after_stats.rows_fetched <= 16,
            "[{storage}] expected bounded fetch for after cursor, got {}",
            after_stats.rows_fetched
        );
        assert_eq!(
            after_rs.to_rows(),
            vec![
                vec![Value::Int64(1611), Value::Int64(80)],
                vec![Value::Int64(1612), Value::Int64(80)],
                vec![Value::Int64(1613), Value::Int64(80)],
                vec![Value::Int64(1614), Value::Int64(80)],
                vec![Value::Int64(1615), Value::Int64(80)],
            ]
        );

        // 3. Mixed-direction index `(score DESC, id ASC)` forward & backward + equality-prefixed
        //    `(cat, score DESC, id ASC)` — compare against reference (full scan without index).
        let mixed_q = "SELECT id, score FROM ledger \
                       WHERE (score < 50 OR (score = 50 AND id > 500)) \
                       ORDER BY score DESC, id ASC LIMIT 6";
        let (mixed_rs, mixed_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, mixed_q).unwrap();
        assert!(
            mixed_stats
                .plan
                .contains("OrderedIndex idx_ledger_score_mixed"),
            "[{storage}] expected idx_ledger_score_mixed, got: {}",
            mixed_stats.plan
        );
        assert!(mixed_stats.rows_fetched <= 16);
        let mut expected_mixed: Vec<(i64, i64)> = (1..=n)
            .map(|i| (i, (i * 17) % 100))
            .filter(|&(i, s)| s < 50 || (s == 50 && i > 500))
            .collect();
        expected_mixed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_mixed.truncate(6);
        assert_eq!(
            mixed_rs.to_rows(),
            expected_mixed
                .into_iter()
                .map(|(i, s)| vec![Value::Int64(i), Value::Int64(s)])
                .collect::<Vec<_>>()
        );

        let eq_mixed_q = "SELECT id, score FROM ledger \
                          WHERE cat = 1 AND ((score = 50 AND id >= 500) OR score < 50) \
                          ORDER BY score DESC, id ASC LIMIT 6";
        let (eq_mixed_rs, eq_mixed_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, eq_mixed_q).unwrap();
        assert!(
            eq_mixed_stats
                .plan
                .contains("OrderedIndex idx_ledger_cat_score"),
            "[{storage}] expected idx_ledger_cat_score, got: {}",
            eq_mixed_stats.plan
        );
        assert!(eq_mixed_stats.rows_fetched <= 16);
        let mut expected_eq_mixed: Vec<(i64, i64)> = (1..=n)
            .filter(|&i| i % 4 == 1)
            .map(|i| (i, (i * 17) % 100))
            .filter(|&(i, s)| s < 50 || (s == 50 && i >= 500))
            .collect();
        expected_eq_mixed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_eq_mixed.truncate(6);
        assert_eq!(
            eq_mixed_rs.to_rows(),
            expected_eq_mixed
                .into_iter()
                .map(|(i, s)| vec![Value::Int64(i), Value::Int64(s)])
                .collect::<Vec<_>>()
        );

        // 4. Nullable columns `(opt_a, opt_b)` in both directions: NULLs on `opt_a` must never
        //    match; rows with `(opt_a < 2, opt_b IS NULL)` must match; rows with
        //    `(opt_a = 2, opt_b IS NULL)` must NOT match.
        let null_lt_q = "SELECT id, opt_a, opt_b FROM ledger \
                         WHERE (opt_a < 2 OR (opt_a = 2 AND opt_b < 500)) \
                         ORDER BY opt_a ASC, opt_b ASC, id ASC";
        let (null_lt_rs, null_lt_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, null_lt_q).unwrap();
        assert!(
            null_lt_stats.plan.contains("OrderedIndex idx_ledger_opt")
                || null_lt_stats.plan.contains("TableColumnsScan")
                || null_lt_stats.plan.contains("RowScan"),
            "[{storage}] unexpected plan: {}",
            null_lt_stats.plan
        );
        let mut expected_null: Vec<(i64, Option<i64>, Option<i64>)> = (1..=n)
            .map(|i| {
                let oa = if i % 11 == 0 { None } else { Some(i % 20) };
                let ob = if i % 7 == 0 { None } else { Some(i) };
                (i, oa, ob)
            })
            .filter(|&(_, oa, ob)| {
                oa.is_some_and(|a| a < 2 || (a == 2 && ob.is_some_and(|b| b < 500)))
            })
            .collect();
        let cmp_asc_nl = |x: Option<i64>, y: Option<i64>| match (x, y) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => a.cmp(&b),
        };
        expected_null.sort_by(|a, b| {
            cmp_asc_nl(a.1, b.1)
                .then_with(|| cmp_asc_nl(a.2, b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        assert_eq!(
            null_lt_rs.to_rows(),
            expected_null
                .into_iter()
                .map(|(i, oa, ob)| vec![
                    Value::Int64(i),
                    oa.map_or(Value::Null, Value::Int64),
                    ob.map_or(Value::Null, Value::Int64),
                ])
                .collect::<Vec<_>>()
        );

        // 5. Composite primary key `(tenant, seq)` keyset pagination + uncommitted overlay.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE events_pk (
                    tenant BIGINT NOT NULL,
                    seq BIGINT NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY (tenant, seq)
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let mut tx = engine.begin();
        for t in 1..=20i64 {
            for s in 1..=25i64 {
                execute_sql_in_txn(
                    &mut tx,
                    &format!("INSERT INTO events_pk VALUES ({t}, {s}, 'p-{t}-{s}')"),
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        engine.checkpoint_flushing().unwrap();

        let mut wtx = engine.begin();
        execute_sql_in_txn(&mut wtx, "INSERT INTO events_pk VALUES (10, 26, 'p-10-26')").unwrap();
        execute_sql_in_txn(
            &mut wtx,
            "DELETE FROM events_pk WHERE tenant = 10 AND seq = 24",
        )
        .unwrap();
        let pk_q = "SELECT tenant, seq FROM events_pk \
                    WHERE (tenant > 10 OR (tenant = 10 AND seq > 22)) \
                    ORDER BY tenant ASC, seq ASC LIMIT 5";
        let (pk_rs, pk_stats) = rizzdb_query::execute_sql_query_with_stats(&wtx, pk_q).unwrap();
        assert!(
            pk_stats.plan.contains("RowRangeScan events_pk"),
            "[{storage}] expected RowRangeScan for composite PK keyset, got: {}",
            pk_stats.plan
        );
        assert!(
            pk_stats.rows_fetched <= 16,
            "[{storage}] expected bounded fetch for composite PK keyset, got {}",
            pk_stats.rows_fetched
        );
        assert_eq!(
            pk_rs.to_rows(),
            vec![
                vec![Value::Int64(10), Value::Int64(23)],
                vec![Value::Int64(10), Value::Int64(25)],
                vec![Value::Int64(10), Value::Int64(26)],
                vec![Value::Int64(11), Value::Int64(1)],
                vec![Value::Int64(11), Value::Int64(2)],
            ]
        );
    }
}

/// PostgreSQL `ORDER BY` NULL ordering (`ASC` -> `NULLS LAST`, `DESC` -> `NULLS FIRST`, explicit
/// `NULLS FIRST`/`NULLS LAST`, multi-column tie-breakers, `LIMIT`/`OFFSET`, `GROUP BY`, `UNION`,
/// and `TopK` heap) plus ordered-index pushdown rules for nullable vs `NOT NULL` columns across
/// both `row` and `column` storage (ADR-0029).
#[test]
fn order_by_nulls_first_last_and_index_pushdown() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(4242)),
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Lsm,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE t (
                    id BIGINT PRIMARY KEY,
                    v BIGINT,
                    nn BIGINT NOT NULL,
                    grp TEXT
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t VALUES
                (1, 20, 20, 'a'),
                (2, NULL, 10, NULL),
                (3, 10, 30, 'b'),
                (4, NULL, 40, 'a'),
                (5, 30, 50, NULL)",
        )
        .unwrap();

        let ids = |sql: &str| -> Vec<i64> {
            let SqlResult::Query(rs) = execute_sql(&engine, sql).unwrap() else {
                panic!("expected rows for {sql}");
            };
            rs.to_rows()
                .into_iter()
                .map(|r| match r[0] {
                    Value::Int64(v) => v,
                    ref other => panic!("expected Int64 id, got {other:?}"),
                })
                .collect()
        };

        // Check every SQL syntax variant both before and after creating ASC/DESC ordered indexes.
        for phase in ["no_index", "with_indexes"] {
            if phase == "with_indexes" {
                execute_sql(&engine, "CREATE INDEX idx_v_asc ON t USING ORDERED (v, id)").unwrap();
                execute_sql(
                    &engine,
                    "CREATE INDEX idx_nn_asc ON t USING ORDERED (nn, id)",
                )
                .unwrap();
                wait_ordered_indexes_ready(&engine, "t");
            }

            // PostgreSQL defaults: ASC -> NULLS LAST, DESC -> NULLS FIRST.
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v, id"),
                vec![3, 1, 5, 2, 4],
                "{storage}/{phase}: bare ORDER BY v"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v ASC, id ASC"),
                vec![3, 1, 5, 2, 4],
                "{storage}/{phase}: ORDER BY v ASC"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC, id ASC"),
                vec![2, 4, 5, 1, 3],
                "{storage}/{phase}: ORDER BY v DESC"
            );

            // Explicit NULLS FIRST / NULLS LAST (with and without ASC/DESC).
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v NULLS FIRST, id ASC"),
                vec![2, 4, 3, 1, 5],
                "{storage}/{phase}: bare NULLS FIRST"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v NULLS LAST, id ASC"),
                vec![3, 1, 5, 2, 4],
                "{storage}/{phase}: bare NULLS LAST"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v ASC NULLS FIRST, id ASC"),
                vec![2, 4, 3, 1, 5],
                "{storage}/{phase}: ASC NULLS FIRST"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v ASC NULLS LAST, id ASC"),
                vec![3, 1, 5, 2, 4],
                "{storage}/{phase}: ASC NULLS LAST"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC NULLS FIRST, id ASC"),
                vec![2, 4, 5, 1, 3],
                "{storage}/{phase}: DESC NULLS FIRST"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC NULLS LAST, id ASC"),
                vec![5, 1, 3, 2, 4],
                "{storage}/{phase}: DESC NULLS LAST"
            );

            // LIMIT / OFFSET (exercises TopK and ordered-index pushdown).
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v ASC, id ASC LIMIT 3"),
                vec![3, 1, 5],
                "{storage}/{phase}: ASC LIMIT 3"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v ASC NULLS FIRST, id ASC LIMIT 3"),
                vec![2, 4, 3],
                "{storage}/{phase}: ASC NULLS FIRST LIMIT 3"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC, id ASC LIMIT 3"),
                vec![2, 4, 5],
                "{storage}/{phase}: DESC LIMIT 3"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC NULLS LAST, id ASC LIMIT 3"),
                vec![5, 1, 3],
                "{storage}/{phase}: DESC NULLS LAST LIMIT 3"
            );
            assert_eq!(
                ids("SELECT id FROM t ORDER BY v DESC, id ASC LIMIT 2 OFFSET 1"),
                vec![4, 5],
                "{storage}/{phase}: DESC LIMIT 2 OFFSET 1"
            );

            // Secondary nullable sort key tie-breaker.
            assert_eq!(
                ids("SELECT id FROM t ORDER BY grp ASC, v DESC NULLS LAST, id ASC"),
                vec![1, 4, 3, 5, 2],
                "{storage}/{phase}: multi-column nullable sort"
            );

            // GROUP BY + ORDER BY NULL ordering.
            let SqlResult::Query(grp_rs) = execute_sql(
                &engine,
                "SELECT grp, COUNT(*) FROM t GROUP BY grp ORDER BY grp ASC",
            )
            .unwrap() else {
                panic!("expected rows");
            };
            assert_eq!(
                grp_rs.to_rows(),
                vec![
                    vec![Value::text("a"), Value::Int64(2)],
                    vec![Value::text("b"), Value::Int64(1)],
                    vec![Value::Null, Value::Int64(2)],
                ],
                "{storage}/{phase}: GROUP BY ORDER BY ASC"
            );

            // UNION + ORDER BY NULLS FIRST / LAST.
            let SqlResult::Query(u_rs) = execute_sql(
                &engine,
                "SELECT v FROM t WHERE id <= 3 UNION ALL SELECT v FROM t WHERE id > 3 ORDER BY v DESC NULLS LAST",
            )
            .unwrap() else {
                panic!("expected rows");
            };
            assert_eq!(
                u_rs.to_rows(),
                vec![
                    vec![Value::Int64(30)],
                    vec![Value::Int64(20)],
                    vec![Value::Int64(10)],
                    vec![Value::Null],
                    vec![Value::Null],
                ],
                "{storage}/{phase}: UNION ALL DESC NULLS LAST"
            );
        }

        // Verify ordered-index pushdown rules (ADR-0029):
        // - NOT NULL column `nn` pushes down for both SQL defaults (ASC NULLS LAST & DESC NULLS FIRST).
        // - Nullable column `v` (index ASC stores NULL first) pushes down for ASC NULLS FIRST and
        //   DESC NULLS LAST (reverse scan), but must NOT push down for ASC NULLS LAST or DESC NULLS FIRST.
        // Enough rows that reading two index entries costs less than scanning the table.
        let rows: Vec<String> = (100..2_100)
            .map(|i| {
                let v = if i % 2 == 0 {
                    "NULL".to_owned()
                } else {
                    i.to_string()
                };
                format!("({i}, {v}, {i}, NULL)")
            })
            .collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO t VALUES {}", rows.join(", ")),
        )
        .unwrap();
        let explain = |sql: &str| -> String {
            let SqlResult::Explain(p) = execute_sql(&engine, &format!("EXPLAIN {sql}")).unwrap()
            else {
                panic!("expected EXPLAIN for {sql}");
            };
            p
        };
        let p_nn_asc = explain("SELECT id, nn FROM t ORDER BY nn ASC, id ASC LIMIT 2");
        assert!(
            p_nn_asc.contains("OrderedIndex idx_nn_asc") && p_nn_asc.contains("keep=first(2)"),
            "{storage}: expected NOT NULL ASC pushdown, got:\n{p_nn_asc}"
        );
        let p_nn_desc = explain("SELECT id, nn FROM t ORDER BY nn DESC, id DESC LIMIT 2");
        assert!(
            p_nn_desc.contains("OrderedIndex idx_nn_asc") && p_nn_desc.contains("keep=last(2)"),
            "{storage}: expected NOT NULL DESC reverse pushdown, got:\n{p_nn_desc}"
        );
        let p_v_nf = explain("SELECT id, v FROM t ORDER BY v ASC NULLS FIRST, id ASC LIMIT 2");
        assert!(
            p_v_nf.contains("OrderedIndex idx_v_asc") && p_v_nf.contains("keep=first(2)"),
            "{storage}: expected nullable ASC NULLS FIRST pushdown, got:\n{p_v_nf}"
        );
        let p_v_desc_nl =
            explain("SELECT id, v FROM t ORDER BY v DESC NULLS LAST, id DESC LIMIT 2");
        assert!(
            p_v_desc_nl.contains("OrderedIndex idx_v_asc") && p_v_desc_nl.contains("keep=last(2)"),
            "{storage}: expected nullable DESC NULLS LAST reverse pushdown, got:\n{p_v_desc_nl}"
        );
        let p_v_asc_default = explain("SELECT id, v FROM t ORDER BY v ASC, id ASC LIMIT 2");
        assert!(
            !p_v_asc_default.contains("keep=first(2)") && !p_v_asc_default.contains("keep=last(2)"),
            "{storage}: nullable ASC NULLS LAST must not push down to ASC NULLS FIRST index, got:\n{p_v_asc_default}"
        );
        let p_v_desc_default = explain("SELECT id, v FROM t ORDER BY v DESC, id DESC LIMIT 2");
        assert!(
            !p_v_desc_default.contains("keep=first(2)")
                && !p_v_desc_default.contains("keep=last(2)"),
            "{storage}: nullable DESC NULLS FIRST must not push down to ASC index reverse scan, got:\n{p_v_desc_default}"
        );
    }
}

/// SQL `CREATE UNIQUE INDEX` validates and publishes synchronously before returning `Ok` across
/// both `row` and `column` storage, with background or manual maintenance:
/// 1. Pre-existing rows are backfilled and enforced on the very next `INSERT`/`UPDATE` (0 ms).
/// 2. Pre-existing duplicates fail `CREATE UNIQUE INDEX` with `Error::UniqueViolation` and drop
///    the failed index so a retry succeeds once duplicates are removed.
/// 3. A concurrent writer racing a duplicate either fails itself or fails `CREATE UNIQUE INDEX`,
///    never leaving duplicates under a live unique index.
#[test]
#[allow(clippy::disallowed_methods)] // spawns a concurrent SQL writer thread to test CREATE UNIQUE INDEX race
fn create_unique_index_is_synchronous_validates_duplicates_and_enforces_immediately() {
    for storage in ["row", "column"] {
        for bg in [false, true] {
            let vfs = std::sync::Arc::new(rizzdb_log::SimVfs::new(if bg { 901 } else { 902 }));
            let cfg = EngineConfig {
                row_storage: if storage == "column" {
                    rizzdb_txn::RowStorage::Column
                } else {
                    rizzdb_txn::RowStorage::Lsm
                },
                maintenance: if bg {
                    rizzdb_txn::Maintenance::Background { workers: 2 }
                } else {
                    rizzdb_txn::Maintenance::Manual
                },
                ..EngineConfig::default()
            };
            let engine = Engine::create(vfs, cfg).unwrap();

            // 1. Populated table (1, 3, and 200 rows) enforces immediately with 0 ms delay.
            for (tag, prefill, using) in [
                ("p1", 1i64, ""),
                ("p3", 3i64, "USING ORDERED"),
                ("p200", 200i64, ""),
            ] {
                let tbl = format!("t_{storage}_{tag}");
                execute_sql(
                    &engine,
                    &format!("CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, u BIGINT) WITH (storage = '{storage}')"),
                )
                .unwrap();
                let vals: Vec<String> = (1..=prefill).map(|i| format!("({i}, {i})")).collect();
                execute_sql(
                    &engine,
                    &format!("INSERT INTO {tbl} VALUES {}", vals.join(",")),
                )
                .unwrap();

                // No explicit `wait_index_ready`: SQL statement itself must wait & enforce.
                execute_sql(
                    &engine,
                    &format!("CREATE UNIQUE INDEX {tbl}_u ON {tbl} {using} (u)"),
                )
                .unwrap();

                let dup_ins = execute_sql(&engine, &format!("INSERT INTO {tbl} VALUES (1001, 1)"));
                assert!(
                    matches!(dup_ins, Err(rizzdb_core::Error::UniqueViolation { .. })),
                    "{storage}/{tag}/bg={bg}: duplicate INSERT after CREATE UNIQUE INDEX must fail immediately, got {dup_ins:?}"
                );
                if prefill > 1 {
                    let dup_upd = execute_sql(
                        &engine,
                        &format!("UPDATE {tbl} SET u = 1 WHERE id = {prefill}"),
                    );
                    assert!(
                        matches!(dup_upd, Err(rizzdb_core::Error::UniqueViolation { .. })),
                        "{storage}/{tag}/bg={bg}: duplicate UPDATE after CREATE UNIQUE INDEX must fail immediately, got {dup_upd:?}"
                    );
                }
            }

            // 2. Pre-existing duplicates fail `CREATE UNIQUE INDEX` with `UniqueViolation`,
            //    drop the index cleanly, and allow retry after deduplication.
            execute_sql(
                &engine,
                &format!(
                    "CREATE TABLE dups (id BIGINT PRIMARY KEY, u BIGINT) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
            execute_sql(&engine, "INSERT INTO dups VALUES (1, 42), (2, 42)").unwrap();
            let err = execute_sql(&engine, "CREATE UNIQUE INDEX dups_u ON dups (u)").unwrap_err();
            assert!(
                matches!(err, rizzdb_core::Error::UniqueViolation { .. }),
                "{storage}/bg={bg}: expected UniqueViolation on pre-existing duplicates, got {err:?}"
            );
            // Index was cleanly dropped so retrying after removing the duplicate succeeds.
            let ro = engine.begin_read_only();
            assert!(
                ro.index("public", "dups_u").is_none(),
                "{storage}/bg={bg}: failed unique index must not remain in catalog"
            );
            drop(ro);
            execute_sql(&engine, "DELETE FROM dups WHERE id = 2").unwrap();
            execute_sql(&engine, "CREATE UNIQUE INDEX dups_u ON dups (u)").unwrap();
            let dup_after = execute_sql(&engine, "INSERT INTO dups VALUES (3, 42)");
            assert!(
                matches!(dup_after, Err(rizzdb_core::Error::UniqueViolation { .. })),
                "{storage}/bg={bg}: retried unique index must enforce immediately, got {dup_after:?}"
            );

            // 3. Concurrent writer racing a duplicate during `CREATE UNIQUE INDEX`: either the
            //    writer fails or `CREATE UNIQUE INDEX` fails with `UniqueViolation` — never both
            //    succeeding with duplicate rows under a live unique index.
            if bg {
                let engine = std::sync::Arc::new(engine);
                execute_sql(
                    &engine,
                    &format!(
                        "CREATE TABLE race (id BIGINT PRIMARY KEY, u BIGINT) WITH (storage = '{storage}')"
                    ),
                )
                .unwrap();
                let vals: Vec<String> = (1..=300i64).map(|i| format!("({i}, {i})")).collect();
                execute_sql(
                    &engine,
                    &format!("INSERT INTO race VALUES {}", vals.join(",")),
                )
                .unwrap();

                let eng_w = std::sync::Arc::clone(&engine);
                let writer = std::thread::spawn(move || {
                    execute_sql(&eng_w, "INSERT INTO race VALUES (9999, 1)")
                });
                let ddl_res = execute_sql(&engine, "CREATE UNIQUE INDEX race_u ON race (u)");
                let write_res = writer.join().unwrap();

                if ddl_res.is_ok() {
                    assert!(
                        write_res.is_err(),
                        "{storage}: both CREATE UNIQUE INDEX and duplicate INSERT succeeded!"
                    );
                    let dup = execute_sql(&engine, "INSERT INTO race VALUES (10000, 1)");
                    assert!(matches!(
                        dup,
                        Err(rizzdb_core::Error::UniqueViolation { .. })
                    ));
                } else {
                    assert!(
                        matches!(ddl_res, Err(rizzdb_core::Error::UniqueViolation { .. })),
                        "{storage}: unexpected DDL error: {ddl_res:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn planner_stop_prefilter_walk_cap_json_cost_and_patch_derived_skip() {
    use rizzdb_core::{ColumnId, KeyRange, RowId};

    let vfs = Arc::new(SimVfs::new(7744));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. Un-prefiltered PK Read::Stop must NOT override a selective secondary equality index.
    execute_sql(
        &engine,
        "CREATE TABLE orders (
            id BIGINT PRIMARY KEY,
            user_id BIGINT NOT NULL,
            total BIGINT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_orders_user ON orders USING ORDERED (user_id)",
    )
    .unwrap();
    wait_ordered_indexes_ready(&engine, "orders");
    let order_vals: Vec<String> = (1..=5_000_i64)
        .map(|id| {
            let uid = if id == 10 || id == 20 {
                1
            } else {
                (id % 500) + 2
            };
            format!("({id}, {uid}, {})", id * 100)
        })
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO orders VALUES {}", order_vals.join(",")),
    )
    .unwrap();
    engine.checkpoint_flushing().unwrap();

    let order_sql = "SELECT id, total FROM orders WHERE user_id = 1 ORDER BY id DESC LIMIT 20";
    let order_plan = match execute_sql(&engine, &format!("EXPLAIN {order_sql}")).unwrap() {
        SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        order_plan.contains("OrderedIndex idx_orders_user"),
        "expected OrderedIndex idx_orders_user over un-prefiltered PK Stop, got:\n{order_plan}"
    );
    assert_eq!(
        query_rows(&engine, order_sql),
        vec![
            vec![Value::Int64(20), Value::Int64(2000)],
            vec![Value::Int64(10), Value::Int64(1000)],
        ]
    );

    // 2. Partition-scoped Prefilter::Rows selectivity, reverse bounded walk cap, unshredded JSON
    //    reconstruction cost, and WriteOp::Patch skipping untouched JSON_BITMAP/FTS columns.
    execute_sql(
        &engine,
        "CREATE TABLE catalog (
            id BIGINT PRIMARY KEY,
            category_id BIGINT NOT NULL,
            rating BIGINT NOT NULL,
            price BIGINT NOT NULL,
            stock BIGINT NOT NULL,
            in_stock BOOL NOT NULL,
            name TEXT NOT NULL,
            specs JSON NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_bm ON catalog USING BITMAP (category_id, in_stock, rating)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_specs ON catalog USING BITMAP (specs)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_fts ON catalog USING FULLTEXT (name)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_rating ON catalog USING ORDERED (category_id, rating, id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_price ON catalog USING ORDERED (price, id)",
    )
    .unwrap();
    wait_ordered_indexes_ready(&engine, "catalog");

    let mut cat_vals = Vec::new();
    for id in 1..=6_000_i64 {
        let cid = (id % 6) + 1;
        let rating = (id % 20) + 31;
        // Put all 'wireless' items in category 4 with low prices so reverse price walk scans
        // many non-matching entries first.
        let (price, name) = if cid == 4 && id <= 600 {
            (id * 10, format!("wireless headset {id}"))
        } else {
            (100_000 + id * 10, format!("laptop workstation {id}"))
        };
        let cpu = match (id / 6) % 3 {
            0 => "M4",
            1 => "Core",
            _ => "Ryzen",
        };
        let ram = if id % 2 == 0 { 16 } else { 32 };
        let brand = if id % 4 == 0 { "Alpha" } else { "Beta" };
        cat_vals.push(format!(
            "({id}, {cid}, {rating}, {price}, 50, true, '{name}', JSON '{{\"cpu\":\"{cpu}\",\"ram\":{ram},\"brand\":\"{brand}\"}}')"
        ));
    }
    for chunk in cat_vals.chunks(500) {
        execute_sql(
            &engine,
            &format!("INSERT INTO catalog VALUES {}", chunk.join(",")),
        )
        .unwrap();
    }
    engine.checkpoint_flushing().unwrap();

    // 2a. Partition-scoped Prefilter::Rows chooses idx_cat_rating over full JsonBitmapScan + Sort.
    let json_order_sql = "SELECT id, rating FROM catalog \
                          WHERE category_id = 1 AND specs->>'brand' = 'Alpha' \
                          ORDER BY rating DESC, id DESC LIMIT 5";
    let json_order_plan = match execute_sql(&engine, &format!("EXPLAIN {json_order_sql}")).unwrap()
    {
        SqlResult::Explain(p) => p,
        other => panic!("expected Explain, got {other:?}"),
    };
    assert!(
        json_order_plan.contains("OrderedIndex idx_cat_rating"),
        "expected OrderedIndex idx_cat_rating with partition-scoped Prefilter::Rows, got:\n{json_order_plan}"
    );
    let mut expected_top5: Vec<(i64, i64)> = (1..=6_000_i64)
        .filter(|&id| (id % 6) + 1 == 1 && id % 4 == 0)
        .map(|id| (id, (id % 20) + 31))
        .collect();
    expected_top5.sort_by_key(|&(id, r)| (std::cmp::Reverse(r), std::cmp::Reverse(id)));
    expected_top5.truncate(5);
    assert_eq!(
        query_rows(&engine, json_order_sql),
        expected_top5
            .into_iter()
            .map(|(id, r)| vec![Value::Int64(id), Value::Int64(r)])
            .collect::<Vec<_>>()
    );

    // 2b. Shredded JSON aggregation over category_id = 1: both BitmapScan and TableColumnsScan
    //     now gather shredded JSON subcolumns directly without full JSON reconstruction.
    let shredded_sql = "SELECT specs->>'cpu', COUNT(*), AVG(JSON_INT(specs, 'ram')) \
                        FROM catalog WHERE category_id = 1 GROUP BY specs->>'cpu' ORDER BY 1 ASC";
    let shredded_rows = query_rows(&engine, shredded_sql);
    assert_eq!(shredded_rows.len(), 3);
    let total_cat1: i64 = shredded_rows
        .iter()
        .map(|r| match r[1] {
            Value::Int64(n) => n,
            ref other => panic!("expected Int64 count, got {other:?}"),
        })
        .sum();
    assert_eq!(total_cat1, 1_000);

    // 2c. Reverse cursor (prev_key_into) + bounded walk cap returns None when exceeded and
    //     exact descending results when uncapped.
    let fts_rev_sql = "SELECT id, price FROM catalog \
                       WHERE MATCH (name) AGAINST ('wireless') \
                       ORDER BY price DESC, id DESC LIMIT 5";
    let mut expected_wireless: Vec<(i64, i64)> = (1..=600_i64)
        .filter(|&id| (id % 6) + 1 == 4)
        .map(|id| (id, id * 10))
        .collect();
    expected_wireless.sort_by_key(|&(id, p)| (std::cmp::Reverse(p), std::cmp::Reverse(id)));
    expected_wireless.truncate(5);
    assert_eq!(
        query_rows(&engine, fts_rev_sql),
        expected_wireless
            .into_iter()
            .map(|(id, p)| vec![Value::Int64(id), Value::Int64(p)])
            .collect::<Vec<_>>()
    );
    {
        let ro = engine.begin_read_only();
        let tid = ro
            .table(&rizzdb_core::ObjectName::in_public("catalog"))
            .unwrap();
        let price_idx = ro
            .indexes_of(tid)
            .into_iter()
            .find(|i| i.name == "idx_cat_price")
            .unwrap()
            .id;
        let keep_low = rizzdb_txn::Candidates::from_sorted([RowId::new(1).sequence]);
        let capped = ro
            .index_range_filter_limit_columns_bounded(
                price_idx,
                &KeyRange::all(),
                true,
                5,
                &(0..2),
                Some(rizzdb_txn::Prefilter::Rows(&keep_low)),
                true,
                Some(32),
                &[],
                &[ColumnId::new(0)],
                |_| true,
            )
            .unwrap();
        assert!(
            capped.is_none(),
            "expected None when reverse walk cap (32) is exceeded"
        );
    }

    // 2d. WriteOp::Patch touching only stock or (stock, in_stock) preserves JSON_BITMAP and FTS
    //     parity without needing untouched JSON/text pre-images, while patching specs updates it.
    execute_sql(&engine, "UPDATE catalog SET stock = 49 WHERE id = 3").unwrap();
    execute_sql(
        &engine,
        "UPDATE catalog SET stock = 0, in_stock = false WHERE id = 3",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM catalog WHERE in_stock = false"
        ),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM catalog WHERE id = 3 AND MATCH (name) AGAINST ('wireless')"
        ),
        vec![vec![Value::Int64(3)]]
    );
    execute_sql(
        &engine,
        "UPDATE catalog SET specs = JSON '{\"cpu\":\"M5\",\"ram\":64,\"brand\":\"Zeta\"}' WHERE id = 3",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM catalog WHERE specs->>'brand' = 'Zeta'"
        ),
        vec![vec![Value::Int64(3)]]
    );
}

#[test]
fn top_n_late_materialization_and_fts_bm25_decoration_parity() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(8820 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE items (
                    id BIGINT PRIMARY KEY,
                    grp BIGINT NOT NULL,
                    price BIGINT,
                    score BIGINT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT NOT NULL,
                    specs JSON NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_price ON items USING ORDERED (price, id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_fts ON items USING FULLTEXT (title, body)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "items");

        let mut rows = Vec::new();
        for id in 1..=1_200_i64 {
            let grp = id % 4;
            let price = if id % 25 == 0 {
                "NULL".to_owned()
            } else {
                (id * 17 % 5_000 + 100).to_string()
            };
            let score = (id * 13) % 80; // intentional ties
            let title = if id % 3 == 0 {
                format!("wireless audio hub {id}")
            } else {
                format!("wired studio monitor {id}")
            };
            let body = if id % 6 == 0 {
                format!(
                    "wireless wireless noise cancelling flagship edition item {id} with long description payload"
                )
            } else {
                format!(
                    "standard precision acoustic monitor unit {id} with extended description payload"
                )
            };
            let brand = if id % 2 == 0 { "Acme" } else { "Nova" };
            rows.push(format!(
                "({id}, {grp}, {price}, {score}, '{title}', '{body}', JSON '{{\"brand\":\"{brand}\",\"tier\":{grp}}}')"
            ));
        }
        for chunk in rows.chunks(300) {
            execute_sql(
                &engine,
                &format!("INSERT INTO items VALUES {}", chunk.join(",")),
            )
            .unwrap();
        }
        engine.checkpoint_flushing().unwrap();

        // 1. Wide-row Top-N late materialization: ties, NULLS FIRST/LAST, OFFSET, residual filter,
        //    JSON payload columns, and uncommitted own writes (INSERT + UPDATE + DELETE).
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            "INSERT INTO items VALUES (2001, 1, NULL, 99, 'wireless beta', 'wireless body', JSON '{\"brand\":\"Own\",\"tier\":9}')",
        )
        .unwrap();
        execute_sql_in_txn(
            &mut tx,
            "UPDATE items SET score = 95, title = 'updated title' WHERE id = 5",
        )
        .unwrap();
        execute_sql_in_txn(&mut tx, "DELETE FROM items WHERE id = 9").unwrap();

        let query_tx = |tx: &mut rizzdb_txn::Txn, sql: &str| -> Vec<Vec<Value>> {
            let SqlResult::Query(rs) = execute_sql_in_txn(tx, sql).unwrap() else {
                panic!("expected query for {sql}");
            };
            rs.to_rows()
        };

        // Compare late-materialized Top-N against full-sort (LIMIT > 4096 disables late Top-N).
        for (tag, limit_clause, order_clause, where_clause) in [
            (
                "ties_offset_filter",
                "LIMIT 7 OFFSET 3",
                "ORDER BY score DESC, id ASC",
                "WHERE grp = 1 AND score >= 40",
            ),
            (
                "nullable_nulls_first",
                "LIMIT 6 OFFSET 1",
                "ORDER BY price ASC NULLS FIRST, score DESC, id ASC",
                "WHERE grp = 1",
            ),
            (
                "nullable_nulls_last",
                "LIMIT 6 OFFSET 2",
                "ORDER BY price DESC NULLS LAST, id DESC",
                "WHERE grp = 1",
            ),
        ] {
            let top_sql = format!(
                "SELECT id, price, score, title, body, specs->>'brand' \
                 FROM items {where_clause} {order_clause} {limit_clause}"
            );
            let full_sql = format!(
                "SELECT id, price, score, title, body, specs->>'brand' \
                 FROM items {where_clause} {order_clause}"
            );
            let got = query_tx(&mut tx, &top_sql);
            let all = query_tx(&mut tx, &full_sql);
            let (lim, off) = match limit_clause {
                "LIMIT 7 OFFSET 3" => (7usize, 3usize),
                "LIMIT 6 OFFSET 1" => (6usize, 1usize),
                "LIMIT 6 OFFSET 2" => (6usize, 2usize),
                _ => unreachable!(),
            };
            let expected: Vec<_> = all.into_iter().skip(off).take(lim).collect();
            assert_eq!(got, expected, "[{storage}] late Top-N mismatch for {tag}");
        }
        drop(tx);

        // 2. FTS + bm25() in SELECT with non-BM25 ORDER BY:
        //    (a) ORDER BY price DESC NULLS LAST, id DESC -> Read::Stop + late fts::decorate_batch.
        //    (b) ORDER BY score DESC, id ASC -> Late Top-N Stage 1 on (score, id) + Stage 2 FTS decoration.
        for (tag, order_clause) in [
            (
                "fts_stop_price_desc",
                "ORDER BY price DESC NULLS LAST, id DESC",
            ),
            ("fts_late_score_desc", "ORDER BY score DESC, id ASC"),
        ] {
            let top_sql = format!(
                "SELECT id, price, score, title, specs->>'brand', bm25() AS rel \
                 FROM items \
                 WHERE MATCH (title, body) AGAINST ('wireless') \
                 {order_clause} LIMIT 8 OFFSET 2"
            );
            let full_sql = format!(
                "SELECT id, price, score, title, specs->>'brand', bm25() AS rel \
                 FROM items \
                 WHERE MATCH (title, body) AGAINST ('wireless') \
                 {order_clause}"
            );
            let got = query_rows(&engine, &top_sql);
            let expected: Vec<_> = query_rows(&engine, &full_sql)
                .into_iter()
                .skip(2)
                .take(8)
                .collect();
            assert_eq!(got.len(), 8, "[{storage}] {tag}: expected 8 rows");
            assert_eq!(
                got, expected,
                "[{storage}] {tag}: FTS late-decorated Top-N must match full-sort rows and BM25 scores exactly"
            );
        }
    }
}

#[test]
fn read_stop_adaptive_max_walk_fallback_on_empty_and_sparse_ranges() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(8840 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE products (
                    id BIGINT PRIMARY KEY,
                    rating BIGINT NOT NULL,
                    price BIGINT NOT NULL,
                    name TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_prod_rating ON products USING ORDERED (rating, id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_prod_price ON products USING ORDERED (price, id)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "products");

        let mut rows = Vec::new();
        for id in 1..=10_000_i64 {
            // Put high ratings strictly on high prices so reverse rating walk sees thousands of
            // misses before hitting low-price rows.
            let rating = id / 100;
            let price = id * 10;
            rows.push(format!("({id}, {rating}, {price}, 'product-{id}')"));
        }
        for chunk in rows.chunks(500) {
            execute_sql(
                &engine,
                &format!("INSERT INTO products VALUES {}", chunk.join(",")),
            )
            .unwrap();
        }
        engine.checkpoint_flushing().unwrap();

        let rtx = engine.begin();

        // 1. Empty price range: Read::Stop on idx_prod_rating hits max_walk and falls back to
        //    idx_prod_price instead of scanning all 10,000 rows.
        let empty_sql = "SELECT id, rating, price, name FROM products \
                         WHERE price BETWEEN 1 AND 5 \
                         ORDER BY rating DESC, id DESC LIMIT 10";
        let (empty_rs, empty_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, empty_sql).unwrap();
        assert_eq!(empty_rs.row_count(), 0);
        assert!(
            empty_stats.rows_fetched <= 5_000,
            "[{storage}] expected max_walk fallback to cap rows_fetched below full 10k scan, got {}",
            empty_stats.rows_fetched
        );

        // 2. Sparse low-price range (11 rows at bottom of rating order): exact Top-5 parity
        //    after max_walk fallback to idx_prod_price.
        let sparse_sql = "SELECT id, rating, price, name FROM products \
                          WHERE price BETWEEN 50 AND 150 \
                          ORDER BY rating DESC, id DESC LIMIT 5";
        let (sparse_rs, sparse_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, sparse_sql).unwrap();
        let mut expected: Vec<(i64, i64, i64)> = (1..=10_000_i64)
            .filter(|&id| (50..=150).contains(&(id * 10)))
            .map(|id| (id, id / 100, id * 10))
            .collect();
        expected.sort_by_key(|&(id, r, _)| (std::cmp::Reverse(r), std::cmp::Reverse(id)));
        expected.truncate(5);
        assert_eq!(
            sparse_rs.to_rows(),
            expected
                .into_iter()
                .map(|(id, r, p)| vec![
                    Value::Int64(id),
                    Value::Int64(r),
                    Value::Int64(p),
                    Value::text(&format!("product-{id}")),
                ])
                .collect::<Vec<_>>(),
            "[{storage}] sparse range fallback results mismatch"
        );
        assert!(
            sparse_stats.rows_fetched <= 5_000,
            "[{storage}] expected max_walk fallback to cap rows_fetched below full 10k scan, got {}",
            sparse_stats.rows_fetched
        );
    }
}

#[test]
fn shredded_json_multi_get_and_bitmap_scan_parity() {
    use rizzdb_core::{ColumnId, DataType, JsonPathProj, RowId};

    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(8860 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE devices (
                    id BIGINT PRIMARY KEY,
                    category_id BIGINT NOT NULL,
                    name TEXT NOT NULL,
                    specs JSON
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_dev_cat ON devices USING BITMAP (category_id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_dev_specs ON devices USING BITMAP (specs)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_dev_fts ON devices USING FULLTEXT (name)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "devices");

        // Flush batch 1 to create shredded column groups, then keep batch 2 in memtable.
        let mut batch1 = Vec::new();
        for id in 1..=1_500_i64 {
            let cat = (id % 15) + 1;
            let name = if id % 10 == 0 {
                format!("workstation pro {id}")
            } else {
                format!("notebook air {id}")
            };
            let specs = if id % 30 == 0 {
                "NULL".to_owned()
            } else {
                let cpu = match id % 3 {
                    0 => "M4",
                    1 => "Core",
                    _ => "Ryzen",
                };
                let ram = if id % 2 == 0 { 16 } else { 32 };
                let weight = if id % 2 == 0 { "1.25" } else { "1.75" };
                let pro = if id % 4 == 0 { "true" } else { "false" };
                let extra = if id % 7 == 0 {
                    format!(",\"note\":\"rare-{id}\"")
                } else {
                    String::new()
                };
                format!(
                    "JSON '{{\"cpu\":\"{cpu}\",\"ram\":{ram},\"weight\":{weight},\"pro\":{pro}{extra}}}'"
                )
            };
            batch1.push(format!("({id}, {cat}, '{name}', {specs})"));
        }
        for chunk in batch1.chunks(300) {
            execute_sql(
                &engine,
                &format!("INSERT INTO devices VALUES {}", chunk.join(",")),
            )
            .unwrap();
        }
        engine.checkpoint_flushing().unwrap();

        // Keep memtable rows alongside flushed column groups.
        execute_sql(
            &engine,
            "INSERT INTO devices VALUES
                (1501, 1, 'workstation pro mem1', JSON '{\"cpu\":\"M4\",\"ram\":64,\"weight\":2.5,\"pro\":true,\"note\":\"mem\"}'),
                (1502, 1, 'workstation pro mem2', NULL)",
        )
        .unwrap();

        // Stage uncommitted own writes (INSERT + UPDATE + DELETE) inside a read-write txn.
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            "INSERT INTO devices VALUES (1503, 1, 'workstation pro own', JSON '{\"cpu\":\"Ryzen\",\"ram\":128,\"weight\":3.0,\"pro\":false,\"note\":\"own\"}')",
        )
        .unwrap();
        execute_sql_in_txn(
            &mut tx,
            "UPDATE devices SET specs = JSON '{\"cpu\":\"M5\",\"ram\":48,\"weight\":1.5,\"pro\":true}' WHERE id = 15",
        )
        .unwrap();
        execute_sql_in_txn(&mut tx, "DELETE FROM devices WHERE id = 30").unwrap();

        // 1. Direct Txn::fetch_rows_columns_with_json parity against full-JSON fetch + eval.
        {
            let tid = tx
                .table(&rizzdb_core::ObjectName::in_public("devices"))
                .unwrap();
            let ids: Vec<RowId> = (1..=1503).step_by(5).map(RowId::new).collect();
            let projs = vec![
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "cpu".to_owned(),
                    target_type: DataType::Text,
                },
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "ram".to_owned(),
                    target_type: DataType::Int64,
                },
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "weight".to_owned(),
                    target_type: DataType::Float64,
                },
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "pro".to_owned(),
                    target_type: DataType::Bool,
                },
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "note".to_owned(),
                    target_type: DataType::Text,
                },
                JsonPathProj {
                    column: ColumnId::new(3),
                    path: "absent".to_owned(),
                    target_type: DataType::Text,
                },
            ];
            let got = tx
                .fetch_rows_columns_with_json(tid, &ids, &[ColumnId::new(0)], &projs)
                .unwrap();
            let raw = tx
                .fetch_rows_columns(tid, &ids, &[ColumnId::new(0), ColumnId::new(3)])
                .unwrap();
            assert_eq!(got.row_ids, raw.row_ids);
            assert_eq!(got.columns.len(), 1 + projs.len());
            for r in 0..raw.row_ids.len() {
                assert_eq!(got.columns[0].get(r), raw.columns[0].get(r));
                let jval = raw.columns[1].get(r);
                for (p, jp) in projs.iter().enumerate() {
                    assert_eq!(
                        got.columns[1 + p].get(r),
                        jp.eval(&jval).unwrap(),
                        "[{storage}] mismatch at row {:?} path {}",
                        raw.row_ids[r],
                        jp.path
                    );
                }
            }
        }

        // 2. SQL BitmapScan + JsonBitmap (Read::Rows) + FTS + Late Top-N with shredded JSON projs.
        let query_tx = |tx: &mut rizzdb_txn::Txn, sql: &str| -> Vec<Vec<Value>> {
            let SqlResult::Query(rs) = execute_sql_in_txn(tx, sql).unwrap() else {
                panic!("expected query for {sql}");
            };
            rs.to_rows()
        };

        // BitmapScan (category_id = 1, ~6.7% selectivity) projecting 5 shredded/residual paths.
        let bm_sql = "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), JSON_FLOAT(specs, 'weight'), \
                             JSON_BOOL(specs, 'pro'), specs->>'note' \
                      FROM devices WHERE category_id = 1 ORDER BY id ASC";
        let bm_rows = query_tx(&mut tx, bm_sql);
        let full_scan_ref = query_tx(
            &mut tx,
            "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), JSON_FLOAT(specs, 'weight'), \
                    JSON_BOOL(specs, 'pro'), specs->>'note' \
             FROM devices WHERE category_id + 0 = 1 ORDER BY id ASC",
        );
        assert_eq!(
            bm_rows, full_scan_ref,
            "[{storage}] BitmapScan shredded JSON parity"
        );

        // JsonBitmap (Read::Rows) projecting shredded + residual JSON paths.
        let jb_sql = "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), specs->>'note' \
                      FROM devices WHERE specs->>'cpu' = 'M4' AND category_id = 1 \
                      ORDER BY id DESC LIMIT 10 OFFSET 2";
        let jb_ref = query_tx(
            &mut tx,
            "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), specs->>'note' \
             FROM devices WHERE category_id + 0 = 1 AND specs->>'cpu' = 'M4' \
             ORDER BY id DESC",
        );
        assert_eq!(
            query_tx(&mut tx, jb_sql),
            jb_ref.into_iter().skip(2).take(10).collect::<Vec<_>>(),
            "[{storage}] JsonBitmap shredded JSON Top-N parity"
        );

        // FTS + shredded JSON projection.
        let fts_sql = "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), bm25() \
                       FROM devices WHERE MATCH (name) AGAINST ('workstation') \
                       ORDER BY id DESC LIMIT 8";
        let fts_ref = query_tx(
            &mut tx,
            "SELECT id, specs->>'cpu', JSON_INT(specs, 'ram'), bm25() \
             FROM devices WHERE MATCH (name) AGAINST ('workstation') \
             ORDER BY id DESC",
        );
        assert_eq!(
            query_tx(&mut tx, fts_sql),
            fts_ref.into_iter().take(8).collect::<Vec<_>>(),
            "[{storage}] FTS shredded JSON parity"
        );
        drop(tx);
    }
}

/// End-to-end ordered and unique index tests for `INTERVAL` and `INTERVAL[]` (`docs/internals/sql-and-types.md`):
/// verifies lossless Index-Only Scan / `MIN`/`MAX` (distinguishing `'1 mon'`, `'30 days'`, and
/// `'720:00:00'`), composite `(iv, b)` ordering, `UNIQUE` rejection of `'30 days'` against
/// `'1 mon'` (both live `INSERT` and `CREATE UNIQUE INDEX` backfill validation), self-update
/// `'1 mon' -> '30 days'`, `EXPLAIN` prefix decoding, LSM `.run` flush/checkpoint, and `VERIFY`.
#[test]
fn interval_and_interval_array_ordered_indexes_preserve_exact_repr_and_unique_semantics() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(90127)),
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Lsm,
                ..EngineConfig::default()
            },
        )
        .unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE durations (
                    id BIGINT PRIMARY KEY,
                    iv INTERVAL,
                    b BIGINT NOT NULL,
                    arr INTERVAL[]
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO durations VALUES
                (1, INTERVAL '1 month', 10, ARRAY[INTERVAL '1 month', NULL, INTERVAL '30 days']),
                (2, INTERVAL '30 days', 20, ARRAY[INTERVAL '30 days', INTERVAL '720 hours']),
                (3, INTERVAL '720 hours', 30, ARRAY[INTERVAL '1 day']),
                (4, INTERVAL '20 months', 40, ARRAY[INTERVAL '20 months']),
                (5, NULL, 50, NULL)",
        )
        .unwrap();
        // Add enough filler rows so the cost-based planner prefers `idx_iv_b` and `idx_arr`
        // (Index-Only Scan) over a full table scan.
        let mut fill_tx = engine.begin();
        for i in 10..=210i64 {
            let days = 100 + i;
            execute_sql_in_txn(
                &mut fill_tx,
                &format!(
                    "INSERT INTO durations VALUES ({i}, INTERVAL '{days} days', {i}, ARRAY[INTERVAL '{days} days'])"
                ),
            )
            .unwrap();
        }
        fill_tx.commit().unwrap();

        execute_sql(
            &engine,
            "CREATE INDEX idx_iv_b ON durations USING ORDERED (iv, b)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_iv_desc ON durations USING ORDERED (iv DESC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_arr ON durations USING ORDERED (arr)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "durations");
        execute_sql(&engine, "ANALYZE durations").unwrap();

        // Flush to LSM `.run` v4 files so `RunWriter::push_entry` suffix checks & on-disk reads
        // are exercised alongside memtable reads.
        engine.checkpoint_flushing().unwrap();

        // Composite `(iv, b)` order + lossless Index-Only Scan decoding of `'1 mon'`, `'30 days'`,
        // `'720:00:00'` and `EXPLAIN` prefix decoding.
        let rtx = engine.begin_read_only();
        let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(
            &rtx,
            "SELECT iv, b FROM durations WHERE iv = INTERVAL '30 days' ORDER BY iv, b",
        )
        .unwrap();
        assert!(
            stats.plan.contains("idx_iv_b"),
            "[{storage}] expected idx_iv_b plan, got: {}",
            stats.plan
        );
        assert_eq!(
            stats.rows_fetched, 3,
            "[{storage}] expected OrderedIndex to fetch only the 3 colliding rows, plan: {}",
            stats.plan
        );
        let rows = rs.to_rows();
        assert_eq!(
            rows.len(),
            3,
            "[{storage}] expected all 3 colliding intervals"
        );
        let want_ivs = [
            (Value::interval(1, 0, 0), Value::Int64(10)),
            (Value::interval(0, 30, 0), Value::Int64(20)),
            (Value::interval(0, 0, 720 * 3_600_000_000), Value::Int64(30)),
        ];
        for (got, (want_iv, want_b)) in rows.iter().zip(&want_ivs) {
            assert!(
                got[0].identical_index_repr(want_iv),
                "[{storage}] lossless interval mismatch: got {:?}, want {:?}",
                got[0],
                want_iv
            );
            assert_eq!(&got[1], want_b);
        }

        // Direct `Txn::index_entries` (no heap fetch) exercises `Key::decode_index` losslessly.
        let durations_id = rtx
            .table(&rizzdb_core::ObjectName::in_public("durations"))
            .unwrap();
        let durations_def = rizzdb_query::Reader::table_def(&rtx, durations_id).unwrap();
        let durations_indexes = rizzdb_query::Reader::indexes_of(&rtx, durations_id);
        let idx_iv_b_def = durations_indexes
            .iter()
            .find(|def| def.name == "idx_iv_b")
            .unwrap();
        let idx_arr_def = durations_indexes
            .iter()
            .find(|def| def.name == "idx_arr")
            .unwrap();
        let iv_cols = [
            rizzdb_core::IndexColumn::of(&durations_def, rizzdb_core::ColumnId::new(1)),
            rizzdb_core::IndexColumn::of(&durations_def, rizzdb_core::ColumnId::new(2)),
        ];
        let iv_range =
            rizzdb_core::KeyRange::index_prefix(&iv_cols, &[Value::interval(0, 30, 0)]).unwrap();
        let decoded_iv_entries = rtx.index_entries(idx_iv_b_def.id, &iv_range, None).unwrap();
        assert_eq!(decoded_iv_entries.len(), 3);
        for ((tuple, _), (want_iv, want_b)) in decoded_iv_entries.iter().zip(&want_ivs) {
            assert!(
                tuple[0].identical_index_repr(want_iv),
                "[{storage}] direct index_entries interval mismatch: got {:?}, want {:?}",
                tuple[0],
                want_iv
            );
            assert_eq!(&tuple[1], want_b);
        }

        // `MIN`/`MAX` extreme optimization over ordered `INTERVAL` index returns exact fields
        // with 0 heap fetches via `index_extreme`.
        let (max_rs, max_stats) =
            rizzdb_query::execute_sql_query_with_stats(&rtx, "SELECT MAX(iv) FROM durations")
                .unwrap();
        assert_eq!(
            max_stats.rows_fetched, 0,
            "[{storage}] expected 0 heap fetches on MAX(iv), plan: {}",
            max_stats.plan
        );
        assert!(max_rs.to_rows()[0][0].identical_index_repr(&Value::interval(20, 0, 0)));

        // `INTERVAL[]` ordered scan + direct `index_entries` decode return exact element fields.
        let (arr_rs, arr_stats) = rizzdb_query::execute_sql_query_with_stats(
            &rtx,
            "SELECT arr FROM durations WHERE arr = '{30 days, NULL, 1 month}'::interval[]",
        )
        .unwrap();
        assert!(
            arr_stats.plan.contains("idx_arr"),
            "[{storage}] expected idx_arr plan, got: {}",
            arr_stats.plan
        );
        assert_eq!(
            arr_stats.rows_fetched, 1,
            "[{storage}] expected OrderedIndex on INTERVAL[] to fetch only 1 matching row, plan: {}",
            arr_stats.plan
        );
        let want_arr = Value::Array(
            rizzdb_core::ArrayVal::from_1d(
                rizzdb_core::ArrayElemType::Interval,
                &[
                    Value::interval(1, 0, 0),
                    Value::Null,
                    Value::interval(0, 30, 0),
                ],
            )
            .unwrap(),
        );
        assert_eq!(arr_rs.row_count(), 1);
        assert!(
            arr_rs.to_rows()[0][0].identical_index_repr(&want_arr),
            "[{storage}] lossless INTERVAL[] mismatch: got {:?}, want {:?}",
            arr_rs.to_rows()[0][0],
            want_arr
        );
        let arr_cols = [rizzdb_core::IndexColumn::of(
            &durations_def,
            rizzdb_core::ColumnId::new(3),
        )];
        let arr_range =
            rizzdb_core::KeyRange::index_prefix(&arr_cols, std::slice::from_ref(&want_arr))
                .unwrap();
        let decoded_arr_entries = rtx.index_entries(idx_arr_def.id, &arr_range, None).unwrap();
        assert_eq!(decoded_arr_entries.len(), 1);
        assert!(
            decoded_arr_entries[0].0[0].identical_index_repr(&want_arr),
            "[{storage}] direct index_entries INTERVAL[] mismatch: got {:?}, want {:?}",
            decoded_arr_entries[0].0[0],
            want_arr
        );
        drop(rtx);

        // `CREATE UNIQUE INDEX` on table with colliding `'1 mon'` & `'30 days'` must fail
        // backfill validation (`UniqueViolation`).
        let uniq_backfill = execute_sql(
            &engine,
            "CREATE UNIQUE INDEX idx_iv_uniq_fail ON durations USING ORDERED (iv)",
        );
        assert!(
            matches!(
                uniq_backfill,
                Err(rizzdb_core::Error::UniqueViolation { .. })
            ),
            "[{storage}] expected UniqueViolation on backfill, got {uniq_backfill:?}"
        );

        // Dedicated unique table: test live `UNIQUE` enforcement, self-update `'1 mon' -> '30 days'`,
        // delete + reinsert (tombstone stepping), and `VERIFY`.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE u_durations (
                    id BIGINT PRIMARY KEY,
                    iv INTERVAL UNIQUE
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "u_durations");
        execute_sql(
            &engine,
            "INSERT INTO u_durations VALUES (1, INTERVAL '1 month'), (2, NULL), (3, NULL)",
        )
        .unwrap();
        engine.checkpoint_flushing().unwrap();

        // Inserting colliding `'30 days'` must fail with `UniqueViolation` even after flush.
        let dup = execute_sql(
            &engine,
            "INSERT INTO u_durations VALUES (4, INTERVAL '30 days')",
        );
        assert!(
            matches!(dup, Err(rizzdb_core::Error::UniqueViolation { .. })),
            "[{storage}] expected UniqueViolation on '30 days' vs '1 month', got {dup:?}"
        );

        // Self-update `'1 month' -> '30 days'` must succeed and update the index lossless trailer.
        execute_sql(
            &engine,
            "UPDATE u_durations SET iv = INTERVAL '30 days' WHERE id = 1",
        )
        .unwrap();
        engine.checkpoint_flushing().unwrap();
        let SqlResult::Query(u_rs) = execute_sql(
            &engine,
            "SELECT iv FROM u_durations WHERE iv = INTERVAL '1 month'",
        )
        .unwrap() else {
            panic!("expected query result");
        };
        assert_eq!(u_rs.row_count(), 1);
        assert!(
            u_rs.to_rows()[0][0].identical_index_repr(&Value::interval(0, 30, 0)),
            "[{storage}] expected updated '30 days' after self-update, got {:?}",
            u_rs.to_rows()[0][0]
        );

        // Deleting row 1 leaves a tombstone; inserting `'720 hours'` and then colliding `'1 month'`
        // exercises stepping past tombstones during unique range-seek probe.
        execute_sql(&engine, "DELETE FROM u_durations WHERE id = 1").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO u_durations VALUES (5, INTERVAL '720 hours')",
        )
        .unwrap();
        let dup2 = execute_sql(
            &engine,
            "INSERT INTO u_durations VALUES (6, INTERVAL '1 month')",
        );
        assert!(
            matches!(dup2, Err(rizzdb_core::Error::UniqueViolation { .. })),
            "[{storage}] expected UniqueViolation after tombstone, got {dup2:?}"
        );

        // Full cross-structure `VERIFY` must report zero findings on both tables.
        let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
        assert!(
            report.findings.is_empty(),
            "[{storage}] verify reported findings: {:?}",
            report.findings
        );
    }
}
