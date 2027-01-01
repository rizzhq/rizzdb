use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

/// `ORDER BY … LIMIT k` equals the first `k` rows of the sorted table: one and two keys,
/// both directions, keys with ties and NULLs (first ascending), `k` below and above the
/// distinct values.
#[test]
fn top_k_equals_the_head_of_the_sorted_rows() {
    let vfs = Arc::new(SimVfs::new(4409));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT, y BIGINT)",
    )
    .unwrap();
    // More rows than a batch: the later batches meet a full heap (its bound on the first
    // key), with rows that tie with the bound, rows beyond it and NULLs.
    let rows: Vec<(i64, Option<i64>, i64)> = (0..1500i64)
        .map(|i| {
            let x = (i % 17 != 0).then_some((i * 37 % 41 - 20) * if i % 2 == 0 { 1 } else { -3 });
            (i, x, i * 7 % 5)
        })
        .collect();
    let tid = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("t"))
        .unwrap();
    let mut tx = engine.begin();
    for &(id, x, y) in &rows {
        tx.insert(
            tid,
            rizzdb_core::Row::new(vec![
                Value::Int64(id),
                x.map_or(Value::Null, Value::Int64),
                Value::Int64(y),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    for desc in [false, true] {
        for two in [false, true] {
            let mut sorted = rows.clone();
            sorted.sort_by(|a, b| {
                let o = match (a.1, b.1) {
                    (None, None) => std::cmp::Ordering::Equal,
                    (None, Some(_)) => {
                        if desc {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Greater
                        }
                    }
                    (Some(_), None) => {
                        if desc {
                            std::cmp::Ordering::Greater
                        } else {
                            std::cmp::Ordering::Less
                        }
                    }
                    (Some(x), Some(y)) => {
                        if desc {
                            y.cmp(&x)
                        } else {
                            x.cmp(&y)
                        }
                    }
                };
                let o = if two { o.then(b.2.cmp(&a.2)) } else { o };
                o.then(a.0.cmp(&b.0))
            });
            for k in [1usize, 3, 10, 64, 499, 1499] {
                let dir = if desc { "DESC" } else { "ASC" };
                let then = if two { ", y DESC" } else { "" };
                let sql = format!("SELECT id, x, y FROM t ORDER BY x {dir}{then}, id LIMIT {k}");
                let want: Vec<Vec<Value>> = sorted[..k]
                    .iter()
                    .map(|(id, x, y)| {
                        vec![
                            Value::Int64(*id),
                            x.map_or(Value::Null, Value::Int64),
                            Value::Int64(*y),
                        ]
                    })
                    .collect();
                assert_eq!(query_rows(&engine, &sql), want, "{sql}");
            }
        }
    }
}

/// `IN` on a one-column primary key is point lookups (`RowPointLookup ... keys=[...]`) in
/// SELECT, UPDATE and DELETE, on a row-primary and a column-primary table, with the rows of
/// the same statement written as a range filter, also for a transaction's own writes.
#[test]
fn in_list_on_the_primary_key_reads_by_key() {
    let engine = Engine::create(Arc::new(SimVfs::new(9101)), EngineConfig::default()).unwrap();
    for (table, storage) in [("r", "row"), ("c", "column")] {
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, grp BIGINT, name TEXT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let values: Vec<String> = (0..200)
            .map(|i| format!("({i}, {}, 'n{i}')", i % 7))
            .collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
        )
        .unwrap();
        let SqlResult::Explain(plan) = execute_sql(
            &engine,
            &format!("EXPLAIN SELECT name FROM {table} WHERE id IN (150, 3, 999, 3) AND grp < 5"),
        )
        .unwrap() else {
            panic!("expected Explain");
        };
        assert!(
            plan.contains(&format!("RowPointLookup {table} keys=[3, 150, 999]")),
            "{plan}"
        );
        // The filter re-checks what the key read leaves: at least `grp < 5`.
        assert!(
            plan.lines()
                .any(|l| l.trim_start().starts_with("Filter") && l.contains("(grp < 5)")),
            "{plan}"
        );
        assert_eq!(
            query_rows(
                &engine,
                &format!(
                    "SELECT id, name FROM {table} WHERE id IN (150, 3, 999, 3) ORDER BY id DESC"
                )
            ),
            vec![
                vec![Value::Int64(150), Value::text("n150")],
                vec![Value::Int64(3), Value::text("n3")],
            ]
        );
        assert_eq!(
            query_rows(
                &engine,
                &format!("SELECT COUNT(*), SUM(grp) FROM {table} WHERE id IN (1, 2, 8, 500)")
            ),
            vec![vec![Value::Int64(3), Value::Int64(4)]]
        );
        // NOT IN and a list with a NULL keep SQL's answers.
        assert_eq!(
            query_rows(
                &engine,
                &format!("SELECT COUNT(*) FROM {table} WHERE id NOT IN (1, 2, 8)")
            ),
            vec![vec![Value::Int64(197)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                &format!("SELECT id FROM {table} WHERE id IN (7, NULL)")
            ),
            vec![vec![Value::Int64(7)]]
        );
        // UPDATE and DELETE by a list; then a transaction's own writes among the keys.
        assert_eq!(
            execute_sql(
                &engine,
                &format!("UPDATE {table} SET name = 'u' WHERE id IN (10, 11, 777)")
            )
            .unwrap(),
            SqlResult::Affected(2)
        );
        assert_eq!(
            execute_sql(
                &engine,
                &format!("DELETE FROM {table} WHERE id IN (11, 12)")
            )
            .unwrap(),
            SqlResult::Affected(2)
        );
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            &format!("INSERT INTO {table} VALUES (300, 1, 'new')"),
        )
        .unwrap();
        execute_sql_in_txn(&mut tx, &format!("DELETE FROM {table} WHERE id = 13")).unwrap();
        execute_sql_in_txn(
            &mut tx,
            &format!("UPDATE {table} SET name = 'w' WHERE id = 14"),
        )
        .unwrap();
        let SqlResult::Query(rs) = execute_sql_in_txn(
            &mut tx,
            &format!(
                "SELECT id, name FROM {table} WHERE id IN (10, 11, 12, 13, 14, 300) ORDER BY id ASC"
            ),
        )
        .unwrap() else {
            panic!("expected Query");
        };
        assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int64(10), Value::text("u")],
                vec![Value::Int64(14), Value::text("w")],
                vec![Value::Int64(300), Value::text("new")],
            ]
        );
    }
}

/// Key ranges equal the rows kept by hand on a row-primary and a column-primary table: a
/// count, aggregates and the rows with a text column, over keys inserted against their
/// order, updated and deleted rows, flushed runs and the memtable.
#[test]
fn key_ranges_equal_the_rows_kept_by_hand() {
    let engine = Engine::create(Arc::new(SimVfs::new(9611)), EngineConfig::default()).unwrap();
    let n = 3000i64;
    // id -> (a, s); ids 7k are updated, ids 11k deleted.
    let row_of = |i: i64| -> Option<(i64, Option<i64>, String)> {
        if i % 11 == 0 {
            return None;
        }
        let a = (i % 13 != 0).then_some(i * 31 % 1009);
        Some(if i % 7 == 0 {
            (i, Some(-1), "u".to_owned())
        } else {
            (i, a, format!("w{}", i % 37))
        })
    };
    let rows: Vec<(i64, Option<i64>, String)> = (0..n).filter_map(row_of).collect();
    let int = Value::Int64;
    for (table, storage) in [("r", "row"), ("c", "column")] {
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, a BIGINT, s TEXT) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        // The second half first: keys against the order of their row ids.
        let ids: Vec<i64> = (n / 2..n).chain(0..n / 2).collect();
        for (k, chunk) in ids.chunks(500).enumerate() {
            let values: Vec<String> = chunk
                .iter()
                .map(|i| {
                    let a = (i % 13 != 0).then_some(i * 31 % 1009);
                    format!(
                        "({i}, {}, 'w{}')",
                        a.map_or("NULL".to_owned(), |a| a.to_string()),
                        i % 37
                    )
                })
                .collect();
            execute_sql(
                &engine,
                &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
            )
            .unwrap();
            if k == 3 {
                engine.checkpoint().unwrap();
            }
        }
        let list = |step: usize| -> String {
            let ids: Vec<String> = (0..n).step_by(step).map(|i| i.to_string()).collect();
            ids.join(", ")
        };
        execute_sql(
            &engine,
            &format!("DELETE FROM {table} WHERE id IN ({})", list(11)),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "UPDATE {table} SET a = -1, s = 'u' WHERE id IN ({})",
                list(7)
            ),
        )
        .unwrap();
        for (filter, lo, hi) in [
            ("id BETWEEN 100 AND 2200", 100, 2200),
            ("id >= 2990", 2990, n),
            ("id < 40", 0, 39),
            ("id > 1400 AND id <= 1600", 1401, 1600),
            ("id BETWEEN 5000 AND 6000", 5000, 6000),
        ] {
            let kept: Vec<&(i64, Option<i64>, String)> =
                rows.iter().filter(|r| r.0 >= lo && r.0 <= hi).collect();
            let sum: Vec<i64> = kept.iter().filter_map(|r| r.1).collect();
            assert_eq!(
                query_rows(
                    &engine,
                    &format!("SELECT COUNT(*), COUNT(a), SUM(a) FROM {table} WHERE {filter}")
                ),
                vec![vec![
                    int(kept.len() as i64),
                    int(sum.len() as i64),
                    if sum.is_empty() {
                        Value::Null
                    } else {
                        int(sum.iter().sum())
                    }
                ]],
                "{table}: {filter}"
            );
            let want: Vec<Vec<Value>> = kept
                .iter()
                .map(|r| vec![int(r.0), Value::text(&r.2)])
                .collect();
            assert_eq!(
                query_rows(
                    &engine,
                    &format!("SELECT id, s FROM {table} WHERE {filter} ORDER BY id")
                ),
                want,
                "{table}: {filter}"
            );
        }
    }
}

/// `IN` and `NOT IN` lists equal the rows kept by hand: short and long lists (past the bound
/// of the point lookups), on the key, an integer, a text and a float column with NULLs, a
/// NULL in the list, on a row-primary and a column-primary table, over flushed runs and the
/// memtable; the same list in `UPDATE` and `DELETE`.
#[test]
fn slow_in_lists_equal_the_rows_kept_by_hand() {
    let engine = Engine::create(Arc::new(SimVfs::new(9601)), EngineConfig::default()).unwrap();
    // id -> (a, s, f)
    type Kept = (i64, Option<i64>, String, Option<f64>);
    let row_of = |i: i64| -> Kept {
        (
            i,
            (i % 13 != 0).then_some(i * 7919 % 10_007),
            format!("w{}", i % 37),
            (i % 5 != 0).then_some((i % 64) as f64 / 4.0),
        )
    };
    let n = 6000;
    let rows: Vec<Kept> = (0..n).map(row_of).collect();
    for (table, storage) in [("r", "row"), ("c", "column")] {
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, a BIGINT, s TEXT, f DOUBLE) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        for (k, chunk) in rows.chunks(500).enumerate() {
            let values: Vec<String> = chunk
                .iter()
                .map(|(i, a, s, f)| {
                    format!(
                        "({i}, {}, '{s}', {})",
                        a.map_or("NULL".to_owned(), |a| a.to_string()),
                        f.map_or("NULL".to_owned(), |f| format!("{f:?}")),
                    )
                })
                .collect();
            execute_sql(
                &engine,
                &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
            )
            .unwrap();
            // The last chunks stay in the memtable.
            if k == 8 {
                engine.checkpoint().unwrap();
            }
        }
    }
    let join = |items: Vec<String>| items.join(", ");
    let ids = |count: i64, step: i64| -> Vec<i64> { (0..count).map(|k| k * step - 50).collect() };
    let in_ids = |list: &[i64]| join(list.iter().map(i64::to_string).collect());
    type Keep = Box<dyn Fn(&Kept) -> Option<bool>>;
    // The list as SQL, and its three-valued result for a row.
    let mut cases: Vec<(String, Keep)> = Vec::new();
    for (count, step) in [(3, 1000), (100, 37), (5000, 1), (5000, 3)] {
        let list = ids(count, step);
        let set: std::collections::BTreeSet<i64> = list.iter().copied().collect();
        let on_a = set.clone();
        cases.push((
            format!("id IN ({})", in_ids(&list)),
            Box::new(move |r| Some(set.contains(&r.0))),
        ));
        cases.push((
            format!("a IN ({})", in_ids(&list)),
            Box::new(move |r| r.1.map(|a| on_a.contains(&a))),
        ));
    }
    cases.push((
        "a IN (7919, NULL, 5831, 7919)".to_owned(),
        Box::new(|r| r.1.and_then(|a| [7919, 5831].contains(&a).then_some(true))),
    ));
    cases.push((
        "a = 7919 OR a = 5831 OR 3824 = a".to_owned(),
        Box::new(|r| r.1.map(|a| [7919, 5831, 3824].contains(&a))),
    ));
    cases.push((
        "s IN ('w3', 'w36', 'nothing', 'w0', 'w3')".to_owned(),
        Box::new(|r| Some(["w3", "w36", "w0"].contains(&r.2.as_str()))),
    ));
    let words: Vec<String> = (0..300).map(|k| format!("'w{}'", k * 2)).collect();
    cases.push((
        format!("s IN ({})", words.join(", ")),
        Box::new(|r| Some(r.2[1..].parse::<i64>().unwrap() % 2 == 0)),
    ));
    cases.push((
        "f IN (0.25, 15.75, 3.0, 99.5)".to_owned(),
        Box::new(|r| r.3.map(|f| [0.25, 15.75, 3.0].contains(&f))),
    ));
    cases.push((
        "f IN (0.25, NULL)".to_owned(),
        Box::new(|r| r.3.and_then(|f| (f == 0.25).then_some(true))),
    ));
    let int = Value::Int64;
    for table in ["r", "c"] {
        for (list, keep) in &cases {
            for negated in [false, true] {
                let kept: Vec<&Kept> = rows.iter().filter(|r| keep(r) == Some(!negated)).collect();
                let filter = if negated {
                    format!("NOT ({list})")
                } else {
                    list.clone()
                };
                let short = &filter[..filter.len().min(60)];
                assert_eq!(
                    query_rows(
                        &engine,
                        &format!("SELECT COUNT(*), SUM(id) FROM {table} WHERE {filter}")
                    ),
                    vec![vec![
                        int(kept.len() as i64),
                        if kept.is_empty() {
                            Value::Null
                        } else {
                            int(kept.iter().map(|r| r.0).sum())
                        }
                    ]],
                    "{table}: {short}"
                );
                // With another conjunct and the rows themselves.
                let want: Vec<Vec<Value>> = kept
                    .iter()
                    .filter(|r| r.0 >= 5900)
                    .map(|r| vec![int(r.0), Value::text(&r.2)])
                    .collect();
                assert_eq!(
                    query_rows(
                        &engine,
                        &format!(
                            "SELECT id, s FROM {table} WHERE id >= 5900 AND ({filter}) ORDER BY id"
                        )
                    ),
                    want,
                    "{table}: {short}"
                );
            }
        }
        // `NOT IN` written as such, with a NULL: no row.
        assert_eq!(
            query_rows(
                &engine,
                &format!("SELECT COUNT(*) FROM {table} WHERE a NOT IN (1, NULL, 2)")
            ),
            vec![vec![int(0)]]
        );
        // The list's range goes to the scan, the list stays in the filter.
        let SqlResult::Explain(plan) = execute_sql(
            &engine,
            &format!(
                "EXPLAIN SELECT COUNT(*) FROM {table} WHERE a IN (40, 7, 300, 7, 12, 9, 1, 2, 3, 4)"
            ),
        )
        .unwrap() else {
            panic!("expected Explain");
        };
        assert!(plan.contains("(a = 40) OR (a = 7)"), "{plan}");
        assert!(plan.contains("pushdown=a in [1, 300]"), "{plan}");
        // Row at a time: the filter of an UPDATE and of a DELETE.
        let list = ids(700, 5);
        let set: std::collections::BTreeSet<i64> = list.iter().copied().collect();
        execute_sql(
            &engine,
            &format!(
                "UPDATE {table} SET s = 'hit' WHERE a IN ({})",
                in_ids(&list)
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "DELETE FROM {table} WHERE a NOT IN ({}) AND id < 3000",
                in_ids(&list)
            ),
        )
        .unwrap();
        let hit = |r: &&Kept| r.1.is_some_and(|a| set.contains(&a));
        let left = rows
            .iter()
            .filter(|r| r.0 >= 3000 || r.1.is_none() || hit(r))
            .count();
        assert_eq!(
            query_rows(
                &engine,
                &format!("SELECT COUNT(*) FROM {table} WHERE s = 'hit'")
            ),
            vec![vec![int(rows.iter().filter(hit).count() as i64)]]
        );
        assert_eq!(
            query_rows(&engine, &format!("SELECT COUNT(*) FROM {table}")),
            vec![vec![int(left as i64)]]
        );
    }
}

#[test]
fn pk_in_list_fast_path_matches_full_planner() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT NOT NULL, val BIGINT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let mut ins = String::from("INSERT INTO t VALUES ");
        for i in 1..=60 {
            if i > 1 {
                ins.push_str(", ");
            }
            ins.push_str(&format!("({i}, 'n{i}', {})", i * 100));
        }
        execute_sql(&e, &ins).unwrap();

        // Literal IN list with duplicates, missing keys, and NULLs.
        let got = query_rows(
            &e,
            "SELECT id, name, val FROM t WHERE id IN (5, 1, 5, 999, NULL, 42, 12)",
        );
        let mut expected = query_rows(
            &e,
            "SELECT id, name, val FROM t WHERE id IN (5, 1, 5, 999, NULL, 42, 12) ORDER BY id ASC",
        );
        let mut got_sorted = got;
        got_sorted.sort_by_key(|r| match r[0] {
            Value::Int64(n) => n,
            _ => unreachable!(),
        });
        expected.sort_by_key(|r| match r[0] {
            Value::Int64(n) => n,
            _ => unreachable!(),
        });
        assert_eq!(got_sorted, expected, "storage={storage} literal IN");
        assert_eq!(got_sorted.len(), 4);

        // Parameterized IN list prepared once and executed with different values and NULLs.
        let prep = rizzdb_query::prepare_sql("SELECT id, name FROM t WHERE id IN ($1, $2, $3, $4)")
            .unwrap();
        let SqlResult::Query(rs) = prep
            .execute(
                &e,
                &[
                    Value::Int64(3),
                    Value::Null,
                    Value::Int64(3),
                    Value::Int64(50),
                ],
            )
            .unwrap()
        else {
            panic!("expected query");
        };
        let mut rows = rs.to_rows();
        rows.sort_by_key(|r| match r[0] {
            Value::Int64(n) => n,
            _ => unreachable!(),
        });
        assert_eq!(
            rows,
            vec![
                vec![Value::Int64(3), Value::text("n3")],
                vec![Value::Int64(50), Value::text("n50")],
            ]
        );

        // LIMIT 0 returns empty result.
        let empty = query_rows(&e, "SELECT id, name FROM t WHERE id IN (1, 2, 3) LIMIT 0");
        assert!(empty.is_empty());

        // All-NULL IN list returns empty result.
        let all_null = query_rows(&e, "SELECT id FROM t WHERE id IN (NULL, NULL)");
        assert!(all_null.is_empty());

        // Type mismatch falls back cleanly to binder diagnostic.
        assert!(
            execute_sql(&e, "SELECT id FROM t WHERE id IN (1, 'not-an-int')").is_err(),
            "storage={storage} type mismatch must error"
        );
    }
}

/// A key-range `COUNT(*)` on a single-column primary key strips its answered range conjuncts
/// and reads only the key tree (zero Bloom probes / zero row-tree lookups), while a projected
/// key-range read over consecutive keys skips Bloom probes for keys falling in the held block.
#[test]
fn key_range_count_reads_only_keys_and_skips_in_block_bloom_probes() {
    let e = Engine::create(
        Arc::new(SimVfs::new(9713)),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Lsm,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE kv (id BIGINT PRIMARY KEY, v BIGINT NOT NULL, note TEXT NOT NULL) WITH (storage = 'row')",
    )
    .unwrap();
    for base in (0..1_000_i64).step_by(200) {
        let vals: Vec<String> = (base..base + 200)
            .map(|i| format!("({i}, {}, 'row-{i:04}-payload-padding')", i * 3))
            .collect();
        execute_sql(&e, &format!("INSERT INTO kv VALUES {}", vals.join(", "))).unwrap();
    }
    let tid = e
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("kv"))
        .unwrap();
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(tid).unwrap();

    // 1. COUNT(*) over PK range: no residual Filter and zero row-tree Bloom probes.
    let count_sql = "SELECT COUNT(*) FROM kv WHERE id BETWEEN 200 AND 799";
    let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {count_sql}")).unwrap() else {
        panic!("expected EXPLAIN");
    };
    assert!(
        plan.contains("RowRangeScan kv range=[200, 800)") && !plan.contains("Filter"),
        "expected answered PK range without residual Filter:\n{plan}"
    );
    let before = e.lsm_cache_stats();
    assert_eq!(query_rows(&e, count_sql), vec![vec![Value::Int64(600)]]);
    let after = e.lsm_cache_stats();
    assert_eq!(
        after.filter_probes - before.filter_probes,
        0,
        "COUNT(*) over PK range must not probe row-tree Bloom filters"
    );

    // 2. Projected key range over 600 consecutive keys: Bloom filter is probed at most once per
    // block held rather than once per key.
    let before = e.lsm_cache_stats();
    let expected_sum: i64 = (200..=799).map(|i| i * 3).sum();
    assert_eq!(
        query_rows(&e, "SELECT SUM(v) FROM kv WHERE id BETWEEN 200 AND 799"),
        vec![vec![Value::Int64(expected_sum)]]
    );
    let probes = e.lsm_cache_stats().filter_probes - before.filter_probes;
    let row_blocks = u64::try_from(e.lsm_status(tid).unwrap().row_blocks).unwrap();
    assert!(
        probes <= row_blocks + 4 && probes < 100,
        "clustered 600-key range should probe at most once per block (got {probes} probes across {row_blocks} row blocks)"
    );

    // 3. Uncommitted own writes (insert, delete, update) still overlay accurately on COUNT(*).
    let mut tx = e.begin();
    let SqlResult::Affected(1) =
        rizzdb_query::execute_sql_in_txn(&mut tx, "DELETE FROM kv WHERE id = 250").unwrap()
    else {
        panic!("expected delete");
    };
    let SqlResult::Affected(1) =
        rizzdb_query::execute_sql_in_txn(&mut tx, "INSERT INTO kv VALUES (1000, 1, 'new')")
            .unwrap()
    else {
        panic!("expected insert");
    };
    let SqlResult::Query(rs) = rizzdb_query::execute_sql_in_txn(
        &mut tx,
        "SELECT COUNT(*) FROM kv WHERE id BETWEEN 200 AND 1000",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(800)]]);
    drop(tx);

    // 4. Composite primary key keeps residual filter for exact range evaluation.
    execute_sql(
        &e,
        "CREATE TABLE cpk (a BIGINT NOT NULL, b BIGINT NOT NULL, v BIGINT, PRIMARY KEY (a, b)) WITH (storage = 'row')",
    )
    .unwrap();
    execute_sql(
        &e,
        "INSERT INTO cpk VALUES (1, 1, 10), (2, 1, 20), (2, 2, 30), (3, 1, 40)",
    )
    .unwrap();
    assert_eq!(
        query_rows(&e, "SELECT COUNT(*) FROM cpk WHERE a > 1 AND a < 3"),
        vec![vec![Value::Int64(2)]]
    );
}

/// `ORDER BY <pk> [ASC|DESC] LIMIT n` pushes down onto the primary-key tree (`RowRangeScan`
/// with `keep=first(n)` / `keep=last(n)`) for both unfiltered pagination and keyset PK ranges,
/// on both column-primary and row-primary tables, including composite PKs, write-set overlay,
/// and chunked early-stopping with a residual filter.
#[test]
fn pk_order_by_limit_pushdown_and_early_stop() {
    for storage in ["column", "row"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(9743)),
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Lsm,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, grp BIGINT NOT NULL, tag TEXT NOT NULL, val BIGINT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&e, "CREATE INDEX idx_items_tag ON items USING BITMAP (tag)").unwrap();
        for base in (1..=2_000_i64).step_by(200) {
            let vals: Vec<String> = (base..base + 200)
                .map(|i| {
                    let tag = if i % 10 == 0 { "hit" } else { "miss" };
                    format!("({i}, {}, '{tag}', {})", i % 50, i * 10)
                })
                .collect();
            execute_sql(&e, &format!("INSERT INTO items VALUES {}", vals.join(", "))).unwrap();
        }
        e.checkpoint_flushing().unwrap();
        let ro = e.begin_read_only();
        let tid = ro
            .table(&rizzdb_core::ObjectName::in_public("items"))
            .unwrap();
        let ts = ro.snapshot().read_ts;
        let indexes = ro.indexes_of(tid);
        drop(ro);
        e.lsm_compact_all(tid).unwrap();
        for ix in indexes {
            if !ix.is_ordered() {
                assert!(e.wait_for_index(ix.id, ts, std::time::Duration::from_secs(5)));
            }
        }

        // 1. Unfiltered ORDER BY id ASC LIMIT 10 OFFSET 0: uses RowRangeScan keep=first(10)
        //    and fetches only 10 rows instead of scanning all 2,000.
        let asc_sql = "SELECT id, tag, val FROM items ORDER BY id ASC LIMIT 10 OFFSET 0";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {asc_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("RowRangeScan items range=(-∞, +∞), keep=first(10)"),
            "storage={storage}: expected unfiltered PK keep=first(10):\n{plan}"
        );
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, asc_sql));
        assert_eq!(
            rows,
            (1..=10_i64)
                .map(|i| vec![
                    Value::Int64(i),
                    Value::text(if i % 10 == 0 { "hit" } else { "miss" }),
                    Value::Int64(i * 10),
                ])
                .collect::<Vec<_>>()
        );
        let fetched = prof.counter(rizzdb_core::profile::Counter::RowsFetched);
        assert_eq!(
            fetched, 10,
            "storage={storage}: expected 10 fetched rows, got {fetched}"
        );

        // 2. Unfiltered ORDER BY id DESC LIMIT 10 (plus extra trailing column on unique PK).
        let desc_sql = "SELECT id, val FROM items ORDER BY id DESC, val ASC LIMIT 10";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {desc_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("RowRangeScan items range=(-∞, +∞), keep=last(10)"),
            "storage={storage}: expected unfiltered PK keep=last(10):\n{plan}"
        );
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, desc_sql));
        assert_eq!(
            rows,
            (1991..=2000_i64)
                .rev()
                .map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                .collect::<Vec<_>>()
        );
        assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 10);

        // 3. Keyset pagination forward & backward (`WHERE id > ...` / `WHERE id < ...`).
        let fwd_sql = "SELECT id, val FROM items WHERE id > 500 ORDER BY id ASC LIMIT 7";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {fwd_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("RowRangeScan items range=[501, +∞), keep=first(7)")
                && !plan.contains("Filter"),
            "storage={storage}: expected keyset PK keep=first(7):\n{plan}"
        );
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, fwd_sql));
        assert_eq!(
            rows,
            (501..=507_i64)
                .map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                .collect::<Vec<_>>()
        );
        assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 7);

        let rev_sql = "SELECT id, val FROM items WHERE id < 500 ORDER BY id DESC LIMIT 7";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {rev_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("RowRangeScan items range=(-∞, 500), keep=last(7)")
                && !plan.contains("Filter"),
            "storage={storage}: expected reverse keyset PK keep=last(7):\n{plan}"
        );
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, rev_sql));
        assert_eq!(
            rows,
            (493..=499_i64)
                .rev()
                .map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                .collect::<Vec<_>>()
        );
        assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 7);

        // 4. Non-zero OFFSET and empty / LIMIT 0 edge cases.
        assert_eq!(
            query_rows(&e, "SELECT id FROM items ORDER BY id ASC LIMIT 5 OFFSET 10"),
            (11..=15_i64)
                .map(|i| vec![Value::Int64(i)])
                .collect::<Vec<_>>()
        );
        assert!(query_rows(&e, "SELECT id FROM items ORDER BY id DESC LIMIT 0").is_empty());
        assert!(
            query_rows(
                &e,
                "SELECT id FROM items WHERE id > 9999 ORDER BY id ASC LIMIT 5"
            )
            .is_empty()
        );

        // 5. Residual filter early-stop on PK-ranged queries (`WHERE id > 100 AND tag = 'hit'`).
        let res_asc =
            "SELECT id, val FROM items WHERE id > 100 AND tag = 'hit' ORDER BY id ASC LIMIT 5";
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, res_asc));
        assert_eq!(
            rows,
            vec![110, 120, 130, 140, 150]
                .into_iter()
                .map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                .collect::<Vec<_>>()
        );
        if storage == "column" {
            assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 5);
        }

        let res_desc =
            "SELECT id, val FROM items WHERE id < 500 AND grp = 0 ORDER BY id DESC LIMIT 4";
        let (rows, prof) = rizzdb_core::profile::capture(|| query_rows(&e, res_desc));
        assert_eq!(
            rows,
            vec![450, 400, 350, 300]
                .into_iter()
                .map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                .collect::<Vec<_>>()
        );
        if storage == "column" {
            assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 4);
        }

        // 6. Uncommitted write-set overlay (delete, update, insert at both ends).
        let mut tx = e.begin();
        rizzdb_query::execute_sql_in_txn(&mut tx, "DELETE FROM items WHERE id IN (1, 2, 2000)")
            .unwrap();
        rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "INSERT INTO items VALUES (-5, 0, 'hit', -50), (2500, 0, 'hit', 25000)",
        )
        .unwrap();
        rizzdb_query::execute_sql_in_txn(&mut tx, "UPDATE items SET val = 999 WHERE id = 3")
            .unwrap();
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "SELECT id, val FROM items ORDER BY id ASC LIMIT 4",
        )
        .unwrap() else {
            panic!("expected query");
        };
        assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int64(-5), Value::Int64(-50)],
                vec![Value::Int64(3), Value::Int64(999)],
                vec![Value::Int64(4), Value::Int64(40)],
                vec![Value::Int64(5), Value::Int64(50)],
            ]
        );
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_in_txn(
            &mut tx,
            "SELECT id, val FROM items ORDER BY id DESC LIMIT 3",
        )
        .unwrap() else {
            panic!("expected query");
        };
        assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int64(2500), Value::Int64(25000)],
                vec![Value::Int64(1999), Value::Int64(19990)],
                vec![Value::Int64(1998), Value::Int64(19980)],
            ]
        );
        drop(tx);

        // 7. Composite PK: prefix ties + equality-prefix ordered suffix.
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE cpk (a BIGINT NOT NULL, b BIGINT NOT NULL, v BIGINT NOT NULL, PRIMARY KEY (a, b)) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO cpk VALUES \
             (1, 10, 100), (1, 20, 200), \
             (2, 10, 300), (2, 20, 400), (2, 30, 500), (2, 40, 600), \
             (3, 10, 700), (3, 20, 800)",
        )
        .unwrap();
        let tail: Vec<String> = (1..=100_i64)
            .map(|b| format!("(4, {b}, {})", b * 10))
            .collect();
        execute_sql(&e, &format!("INSERT INTO cpk VALUES {}", tail.join(", "))).unwrap();
        // Prefix tie at cut (a = 2 spans rows 3..6): must match TableColumnsScan deterministically.
        let tie_rows = query_rows(&e, "SELECT a, b FROM cpk ORDER BY a ASC LIMIT 4");
        assert_eq!(tie_rows.len(), 4);
        assert_eq!(tie_rows[0][0], Value::Int64(1));
        assert_eq!(tie_rows[1][0], Value::Int64(1));
        assert_eq!(tie_rows[2][0], Value::Int64(2));
        assert_eq!(tie_rows[3][0], Value::Int64(2));

        // Equality on leading PK column + ORDER BY second PK column DESC LIMIT 2.
        let eq_suffix_sql = "SELECT a, b, v FROM cpk WHERE a = 2 ORDER BY b DESC LIMIT 2";
        let SqlResult::Explain(plan) =
            execute_sql(&e, &format!("EXPLAIN {eq_suffix_sql}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("RowRangeScan cpk range=[2, 2], keep=last(2)")
                && !plan.contains("Filter"),
            "storage={storage}: expected composite PK suffix keep=last(2):\n{plan}"
        );
        assert_eq!(
            query_rows(&e, eq_suffix_sql),
            vec![
                vec![Value::Int64(2), Value::Int64(40), Value::Int64(600)],
                vec![Value::Int64(2), Value::Int64(30), Value::Int64(500)],
            ]
        );
    }
}

#[test]
fn filtered_pk_equality_prefix_and_deep_limit_order_pushdown() {
    for storage in ["column", "row"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(9710 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE widgets (
                    id BIGINT PRIMARY KEY,
                    cat BIGINT NOT NULL,
                    stock BIGINT NOT NULL,
                    score BIGINT NOT NULL,
                    active BOOL NOT NULL,
                    tag TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let tid = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("widgets"))
            .unwrap();
        let mut tx = engine.begin();
        for i in 1..=3_000_i64 {
            // cat=1 is dense (50%), cat=99 is sparse (5 rows out of 3000).
            let cat = if i <= 5 {
                99
            } else if i % 2 == 0 {
                1
            } else {
                2
            };
            // stock=0 for 10% of rows (300 rows).
            let stock = if i % 10 == 0 { 0 } else { (i % 50) + 1 };
            let score = (i * 37) % 100;
            let active = i % 5 != 0;
            tx.insert(
                tid,
                rizzdb_core::Row::new(vec![
                    Value::Int64(i),
                    Value::Int64(cat),
                    Value::Int64(stock),
                    Value::Int64(score),
                    Value::Bool(active),
                    Value::text(&format!("w{i}")),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_widgets_bm ON widgets USING BITMAP (cat, active)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_widgets_stock ON widgets USING ORDERED (stock, id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_widgets_cat_score ON widgets USING ORDERED (cat, score, id)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "widgets");
        engine.checkpoint().unwrap();

        // Wait for async bitmap index before asserting planner choices.
        {
            let ro = engine.begin_read_only();
            let tid = ro
                .table(&rizzdb_core::ObjectName::in_public("widgets"))
                .unwrap();
            let idxs = ro.indexes_of(tid);
            let ts = ro.snapshot().read_ts;
            drop(ro);
            for idx in idxs {
                if !idx.is_ordered() && !idx.is_fulltext() && !idx.is_json_bitmap() {
                    assert!(engine.wait_for_index(idx.id, ts, std::time::Duration::from_secs(30)));
                }
            }
        }

        let ro = engine.begin_read_only();

        // 1. Equality-prefixed ORDER BY on ordered index `(stock, id)`:
        //    `WHERE stock = 0 ORDER BY stock ASC, id ASC LIMIT 5` (and DESC on pinned col)
        //    must hit `OrderedIndex idx_widgets_stock ... keep=first(5)` / `keep=last(5)`
        //    with exact `rows_fetched = 5`.
        for (sql, expected_keep) in [
            (
                "SELECT id, stock, tag FROM widgets WHERE stock = 0 ORDER BY stock ASC, id ASC LIMIT 5",
                "keep=first(5)",
            ),
            (
                "SELECT id, stock, tag FROM widgets WHERE stock = 0 ORDER BY stock DESC, id ASC LIMIT 5",
                "keep=first(5)",
            ),
            (
                "SELECT id, stock, tag FROM widgets WHERE stock = 0 ORDER BY stock ASC, id DESC LIMIT 5",
                "keep=last(5)",
            ),
        ] {
            let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(&ro, sql).unwrap();
            assert!(
                stats.plan.contains("OrderedIndex idx_widgets_stock")
                    && stats.plan.contains(expected_keep),
                "[{storage}] expected OrderedIndex {expected_keep} for `{sql}`, got: {}",
                stats.plan
            );
            assert_eq!(stats.rows_fetched, 5, "[{storage}] `{sql}`");
            assert_eq!(rs.row_count(), 5);
            let ids: Vec<i64> = rs
                .to_rows()
                .into_iter()
                .map(|r| match r[0] {
                    Value::Int64(v) => v,
                    _ => panic!("expected i64"),
                })
                .collect();
            if expected_keep == "keep=first(5)" {
                assert_eq!(ids, vec![10, 20, 30, 40, 50]);
            } else {
                assert_eq!(ids, vec![3000, 2990, 2980, 2970, 2960]);
            }
        }

        // With residual filter: `WHERE stock = 0 AND active = true ORDER BY stock ASC, id ASC LIMIT 5`
        // uses chunked `OrderedIndex` early-stop.
        let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, stock FROM widgets WHERE stock = 0 AND active = true ORDER BY stock ASC, id ASC LIMIT 5",
        )
        .unwrap();
        assert!(
            stats.plan.contains("OrderedIndex idx_widgets_stock"),
            "[{storage}] expected OrderedIndex early-stop, got: {}",
            stats.plan
        );
        // stock = 0 means i % 10 == 0, which implies i % 5 == 0 -> active is false -> 0 rows.
        assert_eq!(rs.row_count(), 0);

        // 2. Dense filtered PK `ORDER BY id ASC/DESC LIMIT 10` chooses `RowRangeScan`
        //    (bounded early-stop with bitmap prefilter) instead of materializing all 1,497 rows.
        for (sql, expected_ids) in [
            (
                "SELECT id, cat, tag FROM widgets WHERE cat = 1 ORDER BY id ASC LIMIT 5",
                vec![6, 8, 10, 12, 14],
            ),
            (
                "SELECT id, cat, tag FROM widgets WHERE cat = 1 ORDER BY id DESC LIMIT 5",
                vec![3000, 2998, 2996, 2994, 2992],
            ),
        ] {
            let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(&ro, sql).unwrap();
            assert!(
                stats.plan.contains("RowRangeScan widgets"),
                "[{storage}] expected RowRangeScan for dense filtered PK top-N `{sql}`, got: {}",
                stats.plan
            );
            assert_eq!(stats.rows_fetched, 5, "[{storage}] `{sql}`");
            let ids: Vec<i64> = rs
                .to_rows()
                .into_iter()
                .map(|r| match r[0] {
                    Value::Int64(v) => v,
                    _ => panic!("expected i64"),
                })
                .collect();
            assert_eq!(ids, expected_ids);
        }

        // 3. Sparse filter (`cat = 99` has only 5 rows < LIMIT 10) stays on an index lookup
        //    (`BitmapScan idx_widgets_bm` or `OrderedIndex idx_widgets_cat_score range=[99, 99]`)
        //    instead of falling back to a full `RowRangeScan`.
        let (sparse_rs, sparse_stats) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, cat FROM widgets WHERE cat = 99 ORDER BY id ASC LIMIT 10",
        )
        .unwrap();
        assert!(
            (sparse_stats.plan.contains("BitmapScan")
                && sparse_stats.plan.contains("idx_widgets_bm"))
                || (sparse_stats
                    .plan
                    .contains("OrderedIndex idx_widgets_cat_score")
                    && sparse_stats.plan.contains("range=[99, 99]")),
            "[{storage}] expected sparse index lookup (BitmapScan or OrderedIndex), got: {}",
            sparse_stats.plan
        );
        assert_eq!(sparse_rs.row_count(), 5);

        // 4. Deep pagination past `LIMIT + OFFSET > 1024` (`LIMIT 10 OFFSET 1050` -> limit 1060)
        //    stays on an index read (the ordered index's early stop, or the bitmap scan of the
        //    filter when the cost model prices it lower) instead of scanning the table.
        let (deep_rs, deep_stats) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, score FROM widgets WHERE cat = 1 AND active = true ORDER BY score DESC, id DESC LIMIT 10 OFFSET 1050",
        )
        .unwrap();
        assert!(
            deep_stats
                .plan
                .contains("OrderedIndex idx_widgets_cat_score")
                || deep_stats.plan.contains("BitmapScan"),
            "[{storage}] expected an index read for deep pagination (>1024), got: {}",
            deep_stats.plan
        );
        assert_eq!(deep_rs.row_count(), 10);

        // 5. Verify uncommitted write overlay matches exact expected order for equality-prefixed
        //    ordered pushdown and filtered PK pushdown.
        let mut wtx = engine.begin();
        execute_sql_in_txn(
            &mut wtx,
            "INSERT INTO widgets VALUES (0, 1, 0, 99, true, 'new-low')",
        )
        .unwrap();
        execute_sql_in_txn(&mut wtx, "DELETE FROM widgets WHERE id = 10").unwrap();
        let (ov_ord, _) = rizzdb_query::execute_sql_query_with_stats(
            &wtx,
            "SELECT id, stock FROM widgets WHERE stock = 0 ORDER BY stock ASC, id ASC LIMIT 3",
        )
        .unwrap();
        assert_eq!(
            ov_ord.to_rows(),
            vec![
                vec![Value::Int64(0), Value::Int64(0)],
                vec![Value::Int64(20), Value::Int64(0)],
                vec![Value::Int64(30), Value::Int64(0)],
            ]
        );
        let (ov_pk, _) = rizzdb_query::execute_sql_query_with_stats(
            &wtx,
            "SELECT id FROM widgets WHERE cat = 1 ORDER BY id ASC LIMIT 3",
        )
        .unwrap();
        assert_eq!(
            ov_pk.to_rows(),
            vec![
                vec![Value::Int64(0)],
                vec![Value::Int64(6)],
                vec![Value::Int64(8)],
            ]
        );
    }
}

#[test]
fn row_point_and_row_points_report_rows_fetched() {
    let engine = Engine::create(Arc::new(SimVfs::new(1810)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, label TEXT NOT NULL) WITH (storage = 'column')",
    )
    .unwrap();
    for i in 1..=20 {
        execute_sql(
            &engine,
            &format!("INSERT INTO items VALUES ({i}, 'item-{i}')"),
        )
        .unwrap();
    }

    let rtx = engine.begin_read_only();
    let (rs1, st1) = rizzdb_query::execute_sql_query_with_stats(
        &rtx,
        "SELECT id, label FROM items WHERE id = 7",
    )
    .unwrap();
    assert_eq!(rs1.row_count(), 1);
    assert_eq!(st1.rows_fetched, 1);

    let (rs_miss, st_miss) = rizzdb_query::execute_sql_query_with_stats(
        &rtx,
        "SELECT id, label FROM items WHERE id = 999",
    )
    .unwrap();
    assert_eq!(rs_miss.row_count(), 0);
    assert_eq!(st_miss.rows_fetched, 0);

    let (rs_in, st_in) = rizzdb_query::execute_sql_query_with_stats(
        &rtx,
        "SELECT id, label FROM items WHERE id IN (2, 5, 11, 19, 999)",
    )
    .unwrap();
    assert_eq!(rs_in.row_count(), 4);
    assert_eq!(st_in.rows_fetched, 4);
}

#[test]
fn filter_limit_prunes_exact_prefilter_projects_columns_and_counts_rows_fetched() {
    use rizzdb_core::profile::{Counter, capture};
    use rizzdb_txn::RowStorage;

    let vfs = Arc::new(SimVfs::new(1820));
    let cfg = EngineConfig {
        row_storage: RowStorage::Column,
        lsm: rizzdb_txn::LsmConfig {
            group_entries: [32, 32],
            group_bytes: [4096, 4096],
            max_group_entries: 64,
            ..rizzdb_txn::LsmConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs, cfg).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE catalog (
            id BIGINT PRIMARY KEY,
            cat BIGINT NOT NULL,
            in_stock BOOL NOT NULL,
            rating BIGINT NOT NULL,
            score BIGINT NOT NULL,
            big_pad TEXT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_rating ON catalog USING ORDERED (cat, rating, id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_cat_bm ON catalog USING BITMAP (cat, in_stock)",
    )
    .unwrap();

    // Insert 2,000 rows with a wide `big_pad` column that our query will NOT select.
    let pad = "X".repeat(256);
    {
        let tid = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("catalog"))
            .unwrap();
        let mut tx = engine.begin();
        for id in 1..=2_000_i64 {
            let cat = (id % 2) + 1; // 1,000 rows per category
            let in_stock = id % 10 != 0; // 90% in stock
            let rating = ((id / 2) % 50) + 1;
            let score = (id * 7) % 100;
            tx.insert(
                tid,
                rizzdb_core::Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(cat),
                    Value::Bool(in_stock),
                    Value::Int64(rating),
                    Value::Int64(score),
                    Value::text(&format!("{pad}-{id}")),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();
    let ro = engine.begin_read_only();
    let tid = ro
        .table(&rizzdb_core::ObjectName::in_public("catalog"))
        .unwrap();
    let ts = ro.snapshot().read_ts;
    let indexes = ro.indexes_of(tid);
    drop(ro);
    engine.lsm_compact_all(tid).unwrap();
    for ix in indexes {
        if !ix.is_ordered() {
            assert!(engine.wait_for_index(ix.id, ts, std::time::Duration::from_secs(5)));
        }
    }

    // 1. Exact bitmap prefilter (`in_stock = true`) + ordered index (`cat = 1`):
    //    should NOT read `big_pad` and should report exact `Counter::RowsFetched = 12`.
    let q_exact = "SELECT id, rating FROM catalog \
                   WHERE cat = 1 AND in_stock = true \
                   ORDER BY rating DESC, id DESC LIMIT 12";
    let mut expected_exact: Vec<(i64, i64)> = (1..=2_000_i64)
        .filter(|id| (id % 2) + 1 == 1 && id % 10 != 0)
        .map(|id| (id, ((id / 2) % 50) + 1))
        .collect();
    expected_exact.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let expected_exact: Vec<Vec<Value>> = expected_exact
        .into_iter()
        .take(12)
        .map(|(id, r)| vec![Value::Int64(id), Value::Int64(r)])
        .collect();

    let rtx = engine.begin_read_only();
    let ((rs, stats), prof) =
        capture(|| rizzdb_query::execute_sql_query_with_stats(&rtx, q_exact).unwrap());
    assert_eq!(rs.to_rows(), expected_exact);
    assert_eq!(stats.rows_fetched, 12);
    assert_eq!(prof.counter(Counter::RowsFetched), 12);
    // Reading 12 rows of 3 small columns (`id`, `rating`, `in_stock`) without `big_pad` (260 B/row,
    // ~520 KiB total) and without scanning 384 rows' `in_stock` chunks stays tiny in file_read_bytes
    // (including ~40 KiB of cold evictable index/filter/directory metadata for ~135 tiny groups).
    assert!(
        prof.counter(Counter::FileReadBytes) < 96 * 1024,
        "expected projected clean-prefilter fetch to skip wide column and full-chunk predicate reads, got {} bytes",
        prof.counter(Counter::FileReadBytes)
    );

    // 2. Partial bitmap prefilter (`in_stock = true AND score >= 50`): bounded sub-batch fetches.
    let q_partial = "SELECT id, rating, score FROM catalog \
                     WHERE cat = 1 AND in_stock = true AND score >= 50 \
                     ORDER BY rating DESC, id DESC LIMIT 12";
    let mut expected_partial: Vec<(i64, i64, i64)> = (1..=2_000_i64)
        .filter(|id| (id % 2) + 1 == 1 && id % 10 != 0 && (id * 7) % 100 >= 50)
        .map(|id| (id, ((id / 2) % 50) + 1, (id * 7) % 100))
        .collect();
    expected_partial.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let expected_partial: Vec<Vec<Value>> = expected_partial
        .into_iter()
        .take(12)
        .map(|(id, r, s)| vec![Value::Int64(id), Value::Int64(r), Value::Int64(s)])
        .collect();
    let ((rs_p, st_p), prof_p) =
        capture(|| rizzdb_query::execute_sql_query_with_stats(&rtx, q_partial).unwrap());
    assert_eq!(rs_p.to_rows(), expected_partial);
    assert_eq!(st_p.rows_fetched, 12);
    assert_eq!(prof_p.counter(Counter::RowsFetched), 12);

    // 3. Ties at the LIMIT cut (`ORDER BY rating DESC LIMIT 12` without trailing `id`).
    let q_ties = "SELECT id, rating FROM catalog \
                  WHERE cat = 1 AND in_stock = true \
                  ORDER BY rating DESC LIMIT 12";
    let (rs_ties, _) = rizzdb_query::execute_sql_query_with_stats(&rtx, q_ties).unwrap();
    assert_eq!(rs_ties.row_count(), 12);
    for row in rs_ties.to_rows() {
        assert_eq!(row[1], Value::Int64(50));
    }

    // 4. Filtered PK `ORDER BY id DESC LIMIT 12` (scan_range_filter_limit_columns).
    let q_pk = "SELECT id, rating FROM catalog WHERE in_stock = true ORDER BY id DESC LIMIT 12";
    let expected_pk: Vec<Vec<Value>> = (1..=2_000_i64)
        .rev()
        .filter(|id| id % 10 != 0)
        .take(12)
        .map(|id| vec![Value::Int64(id), Value::Int64(((id / 2) % 50) + 1)])
        .collect();
    let ((rs_pk, st_pk), prof_pk) =
        capture(|| rizzdb_query::execute_sql_query_with_stats(&rtx, q_pk).unwrap());
    assert_eq!(rs_pk.to_rows(), expected_pk);
    assert_eq!(st_pk.rows_fetched, 12);
    assert_eq!(prof_pk.counter(Counter::RowsFetched), 12);

    // 5. Dirty bitmap rows: hold `rtx` open so bitmap retains dirty markers after UPDATEs,
    //    then query at a newer snapshot and verify exact results (no stale clean-bitmap hits).
    let top_id = match expected_exact[0][0] {
        Value::Int64(v) => v,
        _ => unreachable!(),
    };
    let flipped_on_id = 2_000_i64;
    execute_sql(
        &engine,
        &format!("UPDATE catalog SET in_stock = false WHERE id = {top_id}"),
    )
    .unwrap();
    execute_sql(
        &engine,
        &format!("UPDATE catalog SET in_stock = true, rating = 50 WHERE id = {flipped_on_id}"),
    )
    .unwrap();
    let rtx2 = engine.begin_read_only();
    let (rs_dirty, _) = rizzdb_query::execute_sql_query_with_stats(&rtx2, q_exact).unwrap();
    let got_ids: Vec<i64> = rs_dirty
        .to_rows()
        .into_iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            _ => unreachable!(),
        })
        .collect();
    assert!(
        !got_ids.contains(&top_id),
        "dirty flipped-off row must not appear"
    );
    assert!(
        got_ids.contains(&flipped_on_id),
        "dirty flipped-on row must appear"
    );
    drop(rtx);

    // 6. Uncommitted own writes (INSERT new top row, UPDATE another off, DELETE a third).
    let mut wtx = engine.begin();
    let second_id = got_ids[0];
    let third_id = got_ids[1];
    execute_sql_in_txn(
        &mut wtx,
        "INSERT INTO catalog VALUES (9999, 1, true, 50, 99, 'own-new')",
    )
    .unwrap();
    execute_sql_in_txn(
        &mut wtx,
        &format!("UPDATE catalog SET in_stock = false WHERE id = {second_id}"),
    )
    .unwrap();
    execute_sql_in_txn(
        &mut wtx,
        &format!("DELETE FROM catalog WHERE id = {third_id}"),
    )
    .unwrap();
    let SqlResult::Query(rs_own) = execute_sql_in_txn(&mut wtx, q_exact).unwrap() else {
        panic!("expected query");
    };
    let own_ids: Vec<i64> = rs_own
        .to_rows()
        .into_iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(own_ids[0], 9999, "own inserted row must be first");
    assert!(
        !own_ids.contains(&second_id),
        "own updated-off row must be excluded"
    );
    assert!(
        !own_ids.contains(&third_id),
        "own deleted row must be excluded"
    );
}

/// Primary-key and ordered-index ranges stream: the rows read are held a bounded batch at a
/// time, so a range whose result fits in the query's pool answers in it however much the scan
/// reads (2,000 rows of 400 bytes from an index range in a 1 MiB pool), a result past the pool
/// fails with `MemoryBudgetExceeded`, and every byte returns to the pool.
#[test]
fn range_scans_stream_within_the_query_pool() {
    let vfs = Arc::new(SimVfs::new(4410));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE wide (id BIGINT PRIMARY KEY, cat BIGINT, pad TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX wide_cat ON wide (cat)").unwrap();
    let tid = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("wide"))
        .unwrap();
    let pad = "w".repeat(392);
    let mut tx = engine.begin();
    for id in 0..8_000i64 {
        tx.insert(
            tid,
            rizzdb_core::Row::new(vec![
                Value::Int64(id),
                Value::Int64(id % 4),
                Value::text(&format!("{id:06}-{pad}")),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    wait_ordered_indexes_ready(&engine, "wide");
    let pool = rizzdb_query::QueryMemoryPool::new(1024 * 1024);
    for (sql, fits) in [
        ("SELECT pad FROM wide WHERE id BETWEEN 0 AND 7999", false),
        ("SELECT pad FROM wide WHERE cat = 1", true),
        ("SELECT pad FROM wide WHERE cat IN (1, 2)", false),
        (
            "SELECT count(*), max(pad) FROM wide WHERE id BETWEEN 0 AND 7999",
            true,
        ),
        ("SELECT pad FROM wide WHERE id BETWEEN 10 AND 19", true),
        (
            "SELECT id FROM wide WHERE cat = 1 ORDER BY cat LIMIT 3",
            true,
        ),
    ] {
        let out = {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(&engine, sql, &st)
        };
        if fits {
            assert!(out.is_ok(), "{sql}: {out:?}");
        } else {
            assert!(
                matches!(out, Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })),
                "{sql}: {out:?}"
            );
        }
        assert_eq!(pool.used(), 0, "{sql}: the pool gets every byte back");
    }
}

/// A prepared key lookup names its columns as the binder does: the same rows and output names
/// as the full path (forced by an extra always-true conjunct), and the same errors.
#[test]
fn prepared_key_lookups_name_columns_as_the_binder_does() {
    let vfs = Arc::new(SimVfs::new(4413));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, w TEXT)",
    )
    .unwrap();
    let values: Vec<String> = (0..40)
        .map(|i| format!("({i}, {}, 'w{}')", 40 - i, i % 3))
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    let run = |sql: &str, params: &[Value]| {
        let prep = rizzdb_query::prepare_sql(sql).unwrap();
        prep.execute(&engine, params).map(|r| match r {
            SqlResult::Query(rs) => (
                rs.columns()
                    .iter()
                    .map(|(n, _)| n.clone())
                    .collect::<Vec<_>>(),
                rs.to_rows(),
            ),
            other => panic!("expected rows, got {other:?}"),
        })
    };
    for (fast, full) in [
        (
            "SELECT v AS id, id AS k FROM t x WHERE x.id = $1",
            "SELECT v AS id, id AS k FROM t x WHERE x.id = $1 AND 1 = 1",
        ),
        (
            "SELECT * FROM t WHERE id = $1 OR id = 7",
            "SELECT * FROM t WHERE (id = $1 OR id = 7) AND 1 = 1",
        ),
        (
            "SELECT id AS x, w FROM t WHERE id >= $1 AND id < 20 ORDER BY x LIMIT 4",
            "SELECT id AS x, w FROM t WHERE id >= $1 AND id < 20 AND 1 = 1 ORDER BY x LIMIT 4",
        ),
        // `ORDER BY id` names the output `id` (column `v`), not the key: no key order.
        (
            "SELECT v AS id FROM t WHERE id >= $1 AND id < 20 ORDER BY id LIMIT 4",
            "SELECT v AS id FROM t WHERE id >= $1 AND id < 20 AND 1 = 1 ORDER BY id LIMIT 4",
        ),
        (
            "SELECT nope FROM t WHERE id = $1",
            "SELECT nope FROM t WHERE id = $1 AND 1 = 1",
        ),
        (
            "SELECT id FROM t x WHERE t.id = $1",
            "SELECT id FROM t x WHERE t.id = $1 AND 1 = 1",
        ),
    ] {
        let params = [Value::Int64(3)];
        let (a, b) = (run(fast, &params), run(full, &params));
        match (&a, &b) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{fast}"),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{fast}"),
            _ => panic!("{fast}: {a:?} vs {b:?}"),
        }
    }
}
