use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

/// Aggregates without GROUP BY fold a batch's columns in place: `COUNT`, `SUM`, `AVG`, `MIN`
/// and `MAX` of integers and floats with and without NULLs, `MIN` / `MAX` of a text, next to
/// a DISTINCT aggregate, under a filter that drops rows, and over no row at all.
#[test]
fn aggregates_without_group_by() {
    let vfs = Arc::new(SimVfs::new(4404));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE m (id BIGINT PRIMARY KEY, y BIGINT NOT NULL, x BIGINT, f FLOAT, s TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO m VALUES (1, 10, 5, 1.5, 'p'), (2, 20, NULL, NULL, NULL),
            (3, 30, -7, -0.5, 'b'), (4, 40, 9, 4.0, 'z'), (5, 50, 5, 2.0, 'p')",
    )
    .unwrap();
    let all = "COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x), SUM(f), MIN(f), MAX(f),
               MIN(s), MAX(s), COUNT(s), SUM(y), MIN(y), MAX(y)";
    assert_eq!(
        query_rows(&engine, &format!("SELECT {all} FROM m")),
        vec![vec![
            Value::Int64(5),
            Value::Int64(4),
            Value::Int64(12),
            Value::float(3.0),
            Value::Int64(-7),
            Value::Int64(9),
            Value::float(7.0),
            Value::float(-0.5),
            Value::float(4.0),
            Value::text("b"),
            Value::text("z"),
            Value::Int64(4),
            Value::Int64(150),
            Value::Int64(10),
            Value::Int64(50),
        ]]
    );
    assert_eq!(
        query_rows(&engine, &format!("SELECT {all} FROM m WHERE x > 0")),
        vec![vec![
            Value::Int64(3),
            Value::Int64(3),
            Value::Int64(19),
            Value::float(19.0 / 3.0),
            Value::Int64(5),
            Value::Int64(9),
            Value::float(7.5),
            Value::float(1.5),
            Value::float(4.0),
            Value::text("p"),
            Value::text("z"),
            Value::Int64(3),
            Value::Int64(100),
            Value::Int64(10),
            Value::Int64(50),
        ]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*), SUM(x), MIN(f), MAX(s), MIN(y) FROM m WHERE id > 100"
        ),
        vec![vec![
            Value::Int64(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(DISTINCT x), SUM(y), MAX(x), MIN(s), COUNT(*) FROM m"
        ),
        vec![vec![
            Value::Int64(3),
            Value::Int64(150),
            Value::Int64(9),
            Value::text("b"),
            Value::Int64(5),
        ]]
    );
}

/// `DISTINCT` in an aggregate: its values (NULLs are none), its output name, in `HAVING`
/// and in an expression; `MIN` and `MAX` take it with no effect; `COUNT(DISTINCT *)` is an
/// error.
#[test]
fn aggregates_over_distinct_values() {
    let vfs = Arc::new(SimVfs::new(4403));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE m (id BIGINT PRIMARY KEY, g TEXT, x BIGINT, f FLOAT, s TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO m VALUES
            (1, 'a', 5, 1.5, 'p'), (2, 'a', 5, 1.5, 'q'), (3, 'a', 7, 2.5, 'p'),
            (4, 'b', NULL, NULL, NULL), (5, 'b', 5, 0.0, 'r'), (6, 'b', 5, -0.0, 'r'),
            (7, NULL, 9, 4.0, 's')",
    )
    .unwrap();
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "SELECT COUNT(DISTINCT x), SUM(DISTINCT x), AVG(DISTINCT x), COUNT(DISTINCT f),
                SUM(DISTINCT f), COUNT(DISTINCT s), COUNT(DISTINCT g), MIN(DISTINCT x),
                MAX(DISTINCT s), COUNT(x), SUM(x) FROM m",
    )
    .unwrap() else {
        panic!("a query");
    };
    let names: Vec<&str> = rs.columns().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "count", "sum", "avg", "count", "sum", "count", "count", "min", "max", "count", "sum"
        ]
    );
    assert_eq!(
        rs.to_rows(),
        vec![vec![
            Value::Int64(3),
            Value::Int64(21),
            Value::float(7.0),
            // 1.5, 2.5, 4.0 and one zero.
            Value::Int64(4),
            Value::float(8.0),
            Value::Int64(4),
            Value::Int64(2),
            Value::Int64(5),
            Value::text("s"),
            Value::Int64(6),
            Value::Int64(36),
        ]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g, COUNT(DISTINCT x), SUM(DISTINCT x), COUNT(DISTINCT s), COUNT(*)
             FROM m WHERE g IS NOT NULL GROUP BY g ORDER BY g ASC"
        ),
        vec![
            vec![
                Value::text("a"),
                Value::Int64(2),
                Value::Int64(12),
                Value::Int64(2),
                Value::Int64(3)
            ],
            vec![
                Value::text("b"),
                Value::Int64(1),
                Value::Int64(5),
                Value::Int64(1),
                Value::Int64(3)
            ],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g FROM m GROUP BY g HAVING COUNT(DISTINCT x) >= 2"
        ),
        vec![vec![Value::text("a")]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(DISTINCT x) * 10 + COUNT(x) FROM m"),
        vec![vec![Value::Int64(36)]]
    );
    // No row: a count of 0, a NULL sum.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(DISTINCT x), SUM(DISTINCT x) FROM m WHERE id > 100"
        ),
        vec![vec![Value::Int64(0), Value::Null]]
    );
    assert!(execute_sql(&engine, "SELECT COUNT(DISTINCT *) FROM m").is_err());
    assert!(execute_sql(&engine, "SELECT SUM(DISTINCT s) FROM m").is_err());
}

#[test]
fn phase45_having_clause() {
    let vfs = Arc::new(SimVfs::new(4502));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE sales (id BIGINT PRIMARY KEY, region TEXT, amount BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO sales VALUES
            (1, 'eu', 10),
            (2, 'eu', 25),
            (3, 'us', 5),
            (4, 'us', 10),
            (5, 'us', 15),
            (6, 'apac', 100)",
    )
    .unwrap();

    // HAVING with aggregate in SELECT and another aggregate only in HAVING.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT region, SUM(amount) AS total
             FROM sales
             GROUP BY region
             HAVING COUNT(*) >= 2 AND SUM(amount) >= 30
             ORDER BY region ASC"
        ),
        vec![
            vec![Value::text("eu"), Value::Int64(35)],
            vec![Value::text("us"), Value::Int64(30)],
        ]
    );

    // HAVING referencing a SELECT alias and parameterized $1 via PreparedSql.
    let q = rizzdb_query::prepare_sql(
        "SELECT region, COUNT(*) AS cnt
         FROM sales
         GROUP BY region
         HAVING cnt >= $1
         ORDER BY cnt DESC, region ASC",
    )
    .unwrap();
    match q.execute(&engine, &[Value::Int64(2)]).unwrap() {
        SqlResult::Query(rs) => assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::text("us"), Value::Int64(3)],
                vec![Value::text("eu"), Value::Int64(2)],
            ]
        ),
        other => panic!("expected Query, got {other:?}"),
    }

    // HAVING on an aggregate-only query without SELECTing the aggregate.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT region FROM sales GROUP BY region HAVING MAX(amount) >= 25 ORDER BY region ASC"
        ),
        vec![vec![Value::text("apac")], vec![Value::text("eu")]]
    );

    // Ungrouped aggregate filtered out by HAVING -> 0 rows.
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM sales HAVING COUNT(*) > 100"),
        Vec::<Vec<Value>>::new()
    );

    // Aggregate function inside WHERE is cleanly refused.
    assert!(matches!(
        execute_sql(&engine, "SELECT region FROM sales WHERE COUNT(*) > 1"),
        Err(Error::InvalidQuery { .. })
    ));
}

/// A `GROUP BY` of several columns with many groups equals the groups by hand: a text and
/// an integer key (one from each side of a join, and of one table), NULL keys, more rows
/// than a batch, keys that repeat within and across batches, on both storages; and the
/// groups in an order, all of them and the first few.
#[test]
fn slow_group_by_several_columns_with_many_groups_equals_the_groups_by_hand() {
    let engine = Engine::create(Arc::new(SimVfs::new(9109)), EngineConfig::default()).unwrap();
    let n = 20_000i64;
    // id -> (k: 0..3000 or NULL, s: text of 7 or NULL, v)
    let row_of = |i: i64| {
        (
            (i % 17 != 0).then_some(i * 7919 % 3000),
            (i % 19 != 0).then(|| format!("s{}", i % 7)),
            i % 100,
        )
    };
    type Key = (Option<String>, Option<i64>);
    let mut by_hand: std::collections::BTreeMap<Key, (i64, i64)> = Default::default();
    let mut joined: std::collections::BTreeMap<Key, (i64, i64)> = Default::default();
    for i in 0..n {
        let (k, s, v) = row_of(i);
        let e = by_hand.entry((s, k)).or_default();
        e.0 += 1;
        e.1 += v;
        if let Some(k) = k {
            let e = joined
                .entry((Some(format!("d{}", k % 11)), Some(k)))
                .or_default();
            e.0 += 1;
            e.1 += v;
        }
    }
    let int = Value::Int64;
    let rows_of = |groups: &std::collections::BTreeMap<Key, (i64, i64)>| -> Vec<Vec<Value>> {
        let mut rows: Vec<Vec<Value>> = groups
            .iter()
            .map(|((s, k), (count, sum))| {
                vec![
                    s.as_deref().map_or(Value::Null, Value::text),
                    k.map_or(Value::Null, int),
                    int(*count),
                    int(*sum),
                ]
            })
            .collect();
        rows.sort();
        rows
    };
    for (table, storage) in [("r", "row"), ("c", "column")] {
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, k BIGINT, s TEXT, v BIGINT) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE d{table} (id BIGINT PRIMARY KEY, name TEXT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let dims: Vec<String> = (0..3000).map(|k| format!("({k}, 'd{}')", k % 11)).collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO d{table} VALUES {}", dims.join(", ")),
        )
        .unwrap();
        let values: Vec<String> = (0..n)
            .map(|i| {
                let (k, s, v) = row_of(i);
                format!(
                    "({i}, {}, {}, {v})",
                    k.map_or("NULL".to_owned(), |k| k.to_string()),
                    s.map_or("NULL".to_owned(), |s| format!("'{s}'")),
                )
            })
            .collect();
        for (at, chunk) in values.chunks(1000).enumerate() {
            execute_sql(
                &engine,
                &format!("INSERT INTO {table} VALUES {}", chunk.join(", ")),
            )
            .unwrap();
            if at == 14 {
                engine.checkpoint().unwrap();
            }
        }
        let mut got = query_rows(
            &engine,
            &format!("SELECT s, k, COUNT(*), SUM(v) FROM {table} GROUP BY s, k"),
        );
        got.sort();
        assert_eq!(got, rows_of(&by_hand), "{table}");
        let mut got = query_rows(
            &engine,
            &format!(
                "SELECT d.name, f.k, COUNT(*), SUM(f.v) FROM {table} f \
                 JOIN d{table} d ON d.id = f.k GROUP BY d.name, f.k"
            ),
        );
        got.sort();
        assert_eq!(got, rows_of(&joined), "{table} joined");
        // The groups in an order, all and the first of them: by the sum (ties by the keys)
        // in both directions, over the join and over the one table.
        for (groups, from) in [
            (
                &joined,
                format!(
                    "SELECT d.name AS s, f.k AS k, COUNT(*) AS n, SUM(f.v) AS t FROM {table} f \
                     JOIN d{table} d ON d.id = f.k GROUP BY d.name, f.k"
                ),
            ),
            (
                &by_hand,
                format!("SELECT s, k, COUNT(*) AS n, SUM(v) AS t FROM {table} GROUP BY s, k"),
            ),
        ] {
            let cmp_pg = |a: &Value, b: &Value, desc: bool| match (a, b) {
                (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                (Value::Null, _) => {
                    if desc {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                }
                (_, Value::Null) => {
                    if desc {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                }
                _ => {
                    if desc {
                        b.cmp(a)
                    } else {
                        a.cmp(b)
                    }
                }
            };
            for desc in [false, true] {
                let mut want = rows_of(groups);
                want.sort_by(|a, b| {
                    cmp_pg(&a[3], &b[3], desc)
                        .then_with(|| cmp_pg(&a[0], &b[0], false))
                        .then_with(|| cmp_pg(&a[1], &b[1], false))
                });
                let order = format!("ORDER BY t{}, s, k", if desc { " DESC" } else { "" });
                assert_eq!(
                    query_rows(&engine, &format!("{from} {order}")),
                    want,
                    "{table} {order}"
                );
                for limit in [1, 10, 300, 2999, 100_000] {
                    assert_eq!(
                        query_rows(&engine, &format!("{from} {order} LIMIT {limit}")),
                        want[..limit.min(want.len())].to_vec(),
                        "{table} {order} {limit}"
                    );
                }
            }
        }
    }
}

#[test]
fn aggregates_over_scalar_expressions() {
    let engine = Engine::create(Arc::new(SimVfs::new(7302)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE order_items (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, qty BIGINT, unit_price BIGINT, discount BIGINT)",
    )
    .unwrap();

    // Empty table: ungrouped aggregates over expressions return 1 row (0 / NULL); grouped returns 0 rows.
    let SqlResult::Query(empty_ungrouped) = execute_sql(
        &engine,
        "SELECT COUNT(qty * unit_price), SUM(qty * unit_price), AVG(qty * unit_price), MIN(qty * unit_price), MAX(qty * unit_price) FROM order_items",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(
        empty_ungrouped.to_rows(),
        vec![vec![
            Value::Int64(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
    let SqlResult::Query(empty_grouped) = execute_sql(
        &engine,
        "SELECT cat, SUM(qty * unit_price) FROM order_items GROUP BY cat",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert!(empty_grouped.to_rows().is_empty());

    execute_sql(
        &engine,
        "INSERT INTO order_items VALUES \
         (1, 'books', 2, 500, 50), \
         (2, 'books', 3, 200, 0), \
         (3, 'books', NULL, 400, 0), \
         (4, 'games', 1, 1000, 100), \
         (5, 'games', 2, 500, 0), \
         (6, 'toys', 4, 100, 10)",
    )
    .unwrap();

    // Ungrouped SUM/AVG/MIN/MAX/COUNT/DISTINCT over expressions (row 3 has NULL qty -> NULL product ignored).
    // Non-null qty * unit_price values: 1000, 600, 1000, 1000, 400 -> sum = 4000, distinct = {400, 600, 1000} (count=3, sum=2000)
    let SqlResult::Query(ungrouped) = execute_sql(
        &engine,
        "SELECT \
             COUNT(*) AS total_rows, \
             COUNT(qty * unit_price) AS priced_rows, \
             SUM(qty * unit_price) AS gross_rev, \
             SUM(DISTINCT qty * unit_price) AS distinct_rev, \
             COUNT(DISTINCT qty * unit_price) AS distinct_cnt, \
             AVG(unit_price - discount) AS avg_net_unit, \
             MIN(qty * unit_price) AS min_line, \
             MAX(qty * unit_price) AS max_line, \
             COUNT(CASE WHEN qty >= 2 THEN 1 END) AS multi_qty \
         FROM order_items",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(
        ungrouped.to_rows(),
        vec![vec![
            Value::Int64(6),
            Value::Int64(5),
            Value::Int64(4000),
            Value::Int64(2000),
            Value::Int64(3),
            Value::float((450.0 + 200.0 + 400.0 + 900.0 + 500.0 + 90.0) / 6.0),
            Value::Int64(400),
            Value::Int64(1000),
            Value::Int64(4),
        ]]
    );

    // Grouped SUM(qty * (unit_price - discount)) with HAVING on expression and alias, plus ORDER BY.
    // books: 2*450 + 3*200 = 1500
    // games: 1*900 + 2*500 = 1900
    // toys:  4*90  = 360
    let SqlResult::Query(grouped) = execute_sql(
        &engine,
        "SELECT cat, SUM(qty * (unit_price - discount)) AS net_rev \
         FROM order_items \
         GROUP BY cat \
         HAVING SUM(qty * (unit_price - discount)) > 500 \
         ORDER BY net_rev DESC",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(
        grouped.to_rows(),
        vec![
            vec![Value::Text("games".into()), Value::Int64(1900)],
            vec![Value::Text("books".into()), Value::Int64(1500)],
        ]
    );

    // HAVING referencing SELECT alias + computed WHERE expression.
    let SqlResult::Query(having_alias) = execute_sql(
        &engine,
        "SELECT cat, SUM(qty * unit_price) AS rev \
         FROM order_items \
         WHERE qty * unit_price >= 500 \
         GROUP BY cat \
         HAVING rev >= 1600 \
         ORDER BY cat ASC",
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(
        having_alias.to_rows(),
        vec![
            vec![Value::Text("books".into()), Value::Int64(1600)],
            vec![Value::Text("games".into()), Value::Int64(2000)],
        ]
    );

    // Prepared statement parameter inside aggregate expression.
    let prep =
        rizzdb_query::prepare_sql("SELECT SUM(qty * $1) FROM order_items WHERE cat = $2").unwrap();
    assert_eq!(prep.param_count(), 2);
    let ro = engine.begin_read_only();
    let rs = prep
        .query(&ro, &[Value::Int64(10), Value::Text("books".into())])
        .unwrap();
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(50)]]);

    // Nested aggregate is cleanly rejected.
    let nested = execute_sql(&engine, "SELECT SUM(COUNT(qty)) FROM order_items");
    assert!(
        matches!(nested, Err(Error::InvalidQuery { .. })),
        "{nested:?}"
    );
}

#[test]
fn order_by_aggregates_ordinals_and_expressions() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(137)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE sales (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, amount BIGINT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO sales VALUES (1,'a',10),(2,'a',40),(3,'b',100),(4,'c',30),(5,'c',30)",
        )
        .unwrap();

        // Projected aggregate without alias stays on the plain planner (Aggregate + Sort + Limit).
        let q = "SELECT grp, SUM(amount) FROM sales GROUP BY grp ORDER BY SUM(amount) DESC LIMIT 2";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {q}")).unwrap() else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("Aggregate") && plan.contains("Sort") && plan.contains("Limit 2"),
            "storage={storage}: expected plain planner top-K aggregate, got:\n{plan}"
        );
        assert_eq!(
            query_rows(&e, q),
            vec![
                vec![Value::text("b"), Value::Int64(100)],
                vec![Value::text("c"), Value::Int64(60)],
            ],
            "storage={storage}"
        );

        // Unprojected aggregate in ORDER BY computes, sorts, limits, then projects.
        assert_eq!(
            query_rows(
                &e,
                "SELECT grp FROM sales GROUP BY grp ORDER BY SUM(amount) DESC LIMIT 2"
            ),
            vec![vec![Value::text("b")], vec![Value::text("c")]],
            "storage={storage} unprojected agg"
        );

        // Unprojected GROUP BY column in ORDER BY.
        assert_eq!(
            query_rows(
                &e,
                "SELECT SUM(amount) FROM sales GROUP BY grp ORDER BY grp ASC"
            ),
            vec![
                vec![Value::Int64(50)],
                vec![Value::Int64(100)],
                vec![Value::Int64(60)],
            ],
            "storage={storage} unprojected group_by"
        );

        // 1-based ordinals in both grouped and non-grouped queries.
        assert_eq!(
            query_rows(
                &e,
                "SELECT grp, COUNT(*), SUM(amount) FROM sales GROUP BY grp ORDER BY 3 DESC, 1 ASC"
            ),
            vec![
                vec![Value::text("b"), Value::Int64(1), Value::Int64(100)],
                vec![Value::text("c"), Value::Int64(2), Value::Int64(60)],
                vec![Value::text("a"), Value::Int64(2), Value::Int64(50)],
            ],
            "storage={storage} ordinal agg"
        );

        // Error diagnostics: out-of-range ordinals and aggregate without GROUP BY.
        assert!(execute_sql(&e, "SELECT grp FROM sales ORDER BY 0").is_err());
        assert!(execute_sql(&e, "SELECT grp FROM sales ORDER BY 5").is_err());
        assert!(execute_sql(&e, "SELECT grp FROM sales ORDER BY SUM(amount) DESC").is_err());
    }
}

#[test]
fn min_and_max_from_pk_and_ordered_index_ends() {
    let int = Value::Int64;
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(74));
        let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, a BIGINT, b BIGINT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&e, "CREATE INDEX idx_a ON items (a)").unwrap();
        execute_sql(&e, "CREATE INDEX idx_b_desc ON items (b DESC)").unwrap();
        execute_sql(&e, "CREATE INDEX idx_cat_b ON items (cat, b DESC)").unwrap();
        let ro = e.begin_read_only();
        let wait_ids: Vec<_> = ["idx_a", "idx_b_desc", "idx_cat_b"]
            .into_iter()
            .map(|n| ro.index("public", n).expect("index"))
            .collect();
        drop(ro);
        for idx_id in wait_ids {
            e.wait_index_ready(idx_id, std::time::Duration::from_secs(10))
                .unwrap();
        }

        // Empty table returns NULL for MIN/MAX while still using IndexExtremes.
        let q_all = "SELECT MIN(id), MAX(id), MIN(a), MAX(a), MIN(b), MAX(b) FROM items";
        let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {q_all}")).unwrap() else {
            panic!("expected EXPLAIN");
        };
        assert!(
            plan.contains("IndexExtremes items")
                && plan.contains("min(id) <- pk")
                && plan.contains("max(id) <- pk")
                && plan.contains("min(a) <- idx_a")
                && plan.contains("max(b) <- idx_b_desc"),
            "storage={storage}: unexpected EXPLAIN:\n{plan}"
        );
        assert_eq!(
            query_rows(&e, q_all),
            vec![vec![Value::Null; 6]],
            "storage={storage} empty table"
        );

        // Insert rows with NULLs on both ASC and DESC indexed columns, flush to runs, then add memtable rows.
        execute_sql(
            &e,
            "INSERT INTO items VALUES \
             (10, 'x', NULL, 50), \
             (20, 'x', 100, NULL), \
             (30, 'y', 5, 200), \
             (40, 'y', NULL, NULL), \
             (50, 'z', 40, -10)",
        )
        .unwrap();
        e.checkpoint().unwrap();
        execute_sql(
            &e,
            "INSERT INTO items VALUES (5, 'x', 200, 15), (60, 'y', NULL, 300)",
        )
        .unwrap();

        assert_eq!(
            query_rows(&e, q_all),
            vec![vec![int(5), int(60), int(5), int(200), int(-10), int(300)]],
            "storage={storage} flushed + memtable"
        );

        // Prefix equality + range on composite ordered index, and all-NULL category.
        execute_sql(&e, "INSERT INTO items VALUES (70, 'nulls', NULL, NULL)").unwrap();
        let q_cat_y = "SELECT MIN(b), MAX(b) FROM items WHERE cat = 'y'";
        let SqlResult::Explain(cat_plan) = execute_sql(&e, &format!("EXPLAIN {q_cat_y}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            cat_plan.contains("IndexExtremes items") && cat_plan.contains("idx_cat_b"),
            "storage={storage}: expected IndexExtremes on idx_cat_b, got:\n{cat_plan}"
        );
        assert_eq!(
            query_rows(&e, q_cat_y),
            vec![vec![int(200), int(300)]],
            "storage={storage} composite index prefix"
        );
        assert_eq!(
            query_rows(
                &e,
                "SELECT MIN(b), MAX(b) FROM items WHERE cat = 'y' AND b < 300"
            ),
            vec![vec![int(200), int(200)]],
            "storage={storage} composite index prefix + range"
        );
        assert_eq!(
            query_rows(&e, "SELECT MIN(b), MAX(b) FROM items WHERE cat = 'nulls'"),
            vec![vec![Value::Null, Value::Null]],
            "storage={storage} all-NULL partition"
        );

        // Snapshot isolation: capture snapshot before deleting both extremes.
        let old_snap = e.begin_read_only();
        execute_sql(&e, "DELETE FROM items WHERE id IN (5, 60)").unwrap();
        // Old snapshot still sees (5, 70) and b max 300.
        let old_rs = rizzdb_query::execute_sql_query(&old_snap, q_all).unwrap();
        assert_eq!(
            old_rs.to_rows(),
            vec![vec![int(5), int(70), int(5), int(200), int(-10), int(300)]],
            "storage={storage} old snapshot"
        );
        drop(old_snap);
        // Current snapshot skips tombstones at both ends.
        assert_eq!(
            query_rows(&e, q_all),
            vec![vec![int(10), int(70), int(5), int(100), int(-10), int(200)]],
            "storage={storage} after deleting committed extremes"
        );

        // Uncommitted own write-set overlay: insert new extremes, update & delete committed extremes.
        let mut txn = e.begin();
        rizzdb_query::execute_sql_in_txn(&mut txn, "INSERT INTO items VALUES (1, 'x', -50, 999)")
            .unwrap();
        rizzdb_query::execute_sql_in_txn(&mut txn, "DELETE FROM items WHERE id = 70").unwrap();
        rizzdb_query::execute_sql_in_txn(&mut txn, "UPDATE items SET b = 25 WHERE id = 50")
            .unwrap();
        let SqlResult::Query(ov_rs) = rizzdb_query::execute_sql_in_txn(&mut txn, q_all).unwrap()
        else {
            panic!("expected query");
        };
        assert_eq!(
            ov_rs.to_rows(),
            vec![vec![int(1), int(50), int(-50), int(100), int(25), int(999)]],
            "storage={storage} own write-set overlay"
        );
        // Deleting all rows in the same txn yields NULLs.
        rizzdb_query::execute_sql_in_txn(&mut txn, "DELETE FROM items WHERE id >= 0").unwrap();
        let SqlResult::Query(empty_ov) = rizzdb_query::execute_sql_in_txn(&mut txn, q_all).unwrap()
        else {
            panic!("expected query");
        };
        assert_eq!(
            empty_ov.to_rows(),
            vec![vec![Value::Null; 6]],
            "storage={storage} all deleted in own txn"
        );
        drop(txn);

        // Composite primary key MIN/MAX (both leading col and trailing col after prefix equality).
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE comp (k1 TEXT NOT NULL, k2 BIGINT NOT NULL, v BIGINT, PRIMARY KEY (k1, k2)) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO comp VALUES ('a', 10, 1), ('a', 30, 2), ('b', 5, 3), ('b', 20, 4), ('b', 40, 5)",
        )
        .unwrap();
        let q_comp = "SELECT MIN(k2), MAX(k2) FROM comp WHERE k1 = 'b' AND k2 > 5";
        let SqlResult::Explain(comp_plan) = execute_sql(&e, &format!("EXPLAIN {q_comp}")).unwrap()
        else {
            panic!("expected EXPLAIN");
        };
        assert!(
            comp_plan.contains("IndexExtremes comp") && comp_plan.contains("pk"),
            "storage={storage}: expected IndexExtremes on composite pk, got:\n{comp_plan}"
        );
        assert_eq!(
            query_rows(&e, q_comp),
            vec![vec![int(20), int(40)]],
            "storage={storage} composite pk"
        );
        assert_eq!(
            query_rows(&e, "SELECT MIN(k1), MAX(k1) FROM comp"),
            vec![vec![Value::text("a"), Value::text("b")]],
            "storage={storage} composite pk leading col"
        );

        // Reopen and re-verify persisted runs.
        e.checkpoint().unwrap();
        drop(e);
        let e = Engine::open(vfs, EngineConfig::default()).unwrap();
        assert_eq!(
            query_rows(&e, q_all),
            vec![vec![int(10), int(70), int(5), int(100), int(-10), int(200)]],
            "storage={storage} after reopen"
        );
        // The extremes are read from the keys: no row is fetched.
        let ro = e.begin_read_only();
        let (res, stats) =
            rizzdb_query::execute_sql_query_with_stats(&ro, "SELECT MIN(id), MAX(b) FROM items")
                .unwrap();
        assert_eq!(res.to_rows(), vec![vec![int(10), int(200)]]);
        assert_eq!(stats.rows_fetched, 0, "storage={storage} zero row fetches");
    }
}

#[test]
fn high_cardinality_text_and_wide_int_group_by_with_nulls_and_repeats() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE agg_src ( \
            id BIGINT PRIMARY KEY, \
            sess TEXT, \
            uid BIGINT, \
            tag TEXT NOT NULL, \
            val BIGINT NOT NULL \
        ) WITH (storage = 'column')",
    )
    .unwrap();

    // Build > 200 rows spanning multiple 64-row hash-prefetch chunks with:
    // - consecutive repeated Text and Int64 keys
    // - NULLs interspersed right after a key switch across a 64-row chunk boundary
    //   (testing `"k_prev"` -> `"k_new"` -> NULL -> `"k_prev"` lockstep)
    // - wide Int64 span (> DENSE_GROUP_MAX = 65_536) and negative values
    // - high-cardinality Text keys (Plain/FSST) alongside low-cardinality Dict `tag`
    let mut rows_sql = Vec::new();
    let mut expected_text: std::collections::BTreeMap<Option<String>, (i64, i64, i64)> =
        std::collections::BTreeMap::new();
    let mut expected_int: std::collections::BTreeMap<Option<i64>, (i64, i64, i64)> =
        std::collections::BTreeMap::new();

    for i in 0..220i64 {
        let sess: Option<String> = match i {
            63 => Some("edge_a".to_owned()),
            64 => Some("edge_b".to_owned()),
            65 => None,
            66 => Some("edge_a".to_owned()),
            67 => Some("edge_a".to_owned()),
            _ if i % 17 == 0 => None,
            _ => Some(format!("sess_{:04}", i / 3)),
        };
        let uid: Option<i64> = match i {
            63 => Some(1_000_000),
            64 => Some(-500_000),
            65 => None,
            66 => Some(1_000_000),
            67 => Some(1_000_000),
            _ if i % 19 == 0 => None,
            _ => Some((i / 2) * 10_000 - 200_000),
        };
        let tag = match i % 4 {
            0 => "alpha_one",
            1 => "alpha_two",
            2 => "beta_skip",
            _ => "alpha_three",
        };
        let val = (i * 7) % 101 - 20;

        let e_t = expected_text
            .entry(sess.clone())
            .or_insert((0, 0, i64::MIN));
        e_t.0 += 1;
        e_t.1 += val;
        e_t.2 = e_t.2.max(val);

        let e_i = expected_int.entry(uid).or_insert((0, 0, i64::MIN));
        e_i.0 += 1;
        e_i.1 += val;
        e_i.2 = e_i.2.max(val);

        let sess_lit = match &sess {
            Some(s) => format!("'{s}'"),
            None => "NULL".to_owned(),
        };
        let uid_lit = match uid {
            Some(u) => u.to_string(),
            None => "NULL".to_owned(),
        };
        rows_sql.push(format!(
            "({}, {sess_lit}, {uid_lit}, '{tag}', {val})",
            i + 1
        ));
    }
    execute_sql(
        &engine,
        &format!("INSERT INTO agg_src VALUES {}", rows_sql.join(", ")),
    )
    .unwrap();
    engine.checkpoint().unwrap();

    // 1. 1-key Text GROUP BY (nullable, consecutive repeats, chunk-boundary NULLs) with COUNT/SUM/MAX.
    let got_text = query_rows(
        &engine,
        "SELECT sess, COUNT(*), SUM(val), MAX(val) FROM agg_src GROUP BY sess",
    );
    let mut got_text_map = std::collections::BTreeMap::new();
    for r in got_text {
        let k = match &r[0] {
            Value::Null => None,
            Value::Text(s) => Some(s.to_string()),
            other => panic!("unexpected key {other:?}"),
        };
        let (Value::Int64(c), Value::Int64(s), Value::Int64(m)) = (&r[1], &r[2], &r[3]) else {
            panic!("unexpected aggs {r:?}");
        };
        got_text_map.insert(k, (*c, *s, *m));
    }
    assert_eq!(got_text_map, expected_text);

    // 2. 1-key wide-span nullable Int64 GROUP BY with COUNT/SUM/MAX (exceeds DENSE_GROUP_MAX).
    let got_int = query_rows(
        &engine,
        "SELECT uid, COUNT(*), SUM(val), MAX(val) FROM agg_src GROUP BY uid",
    );
    let mut got_int_map = std::collections::BTreeMap::new();
    for r in got_int {
        let k = match &r[0] {
            Value::Null => None,
            Value::Int64(n) => Some(*n),
            other => panic!("unexpected key {other:?}"),
        };
        let (Value::Int64(c), Value::Int64(s), Value::Int64(m)) = (&r[1], &r[2], &r[3]) else {
            panic!("unexpected aggs {r:?}");
        };
        got_int_map.insert(k, (*c, *s, *m));
    }
    assert_eq!(got_int_map, expected_int);

    // 3. DictText LIKE filter preserved into GROUP BY + vectorized CASE expression.
    let got_like = query_rows(
        &engine,
        "SELECT tag, COUNT(*), SUM(CASE WHEN val >= 0 THEN val ELSE 0 END) \
         FROM agg_src \
         WHERE tag LIKE 'alpha_%' \
         GROUP BY tag \
         ORDER BY tag ASC",
    );
    assert_eq!(got_like.len(), 3);
    assert_eq!(got_like[0][0], Value::text("alpha_one"));
    assert_eq!(got_like[1][0], Value::text("alpha_three"));
    assert_eq!(got_like[2][0], Value::text("alpha_two"));
    let total_alpha: i64 = got_like
        .iter()
        .map(|r| match r[1] {
            Value::Int64(n) => n,
            _ => unreachable!(),
        })
        .sum();
    assert_eq!(total_alpha, 165);
}

/// Two-column `GROUP BY` over a flushed dictionary text column after updates introduce text
/// values outside the flushed dictionary (non-empty `Dict::extra`) must not panic and must match
/// exact group counts on both row and column storage.
#[test]
fn two_column_group_by_with_dict_extra_on_both_storages() {
    use std::collections::BTreeMap;

    for row_storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(4410));
        let cfg = EngineConfig {
            row_storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c TEXT)",
        )
        .unwrap();

        // Insert 3,000 rows so scanning spans multiple batches sharing the flushed dictionary.
        let total = 3_000i64;
        let mut expected_ac: BTreeMap<(Option<i64>, Option<String>), i64> = BTreeMap::new();
        let mut expected_bc: BTreeMap<(String, Option<String>), i64> = BTreeMap::new();
        for start in (0..total).step_by(500) {
            let mut sql = String::from("INSERT INTO t VALUES ");
            for id in start..start + 500 {
                if id > start {
                    sql.push(',');
                }
                let a = (id != 0).then_some(id % 13);
                let b = format!("grp_{:02}", id % 7);
                let c = (id != 1).then(|| format!("cat_{:02}", id % 10));
                let a_lit = a.map_or_else(|| "NULL".to_owned(), |v| v.to_string());
                let c_lit = c
                    .as_ref()
                    .map_or_else(|| "NULL".to_owned(), |v| format!("'{v}'"));
                sql.push_str(&format!("({id}, {a_lit}, '{b}', {c_lit})"));
                *expected_ac.entry((a, c.clone())).or_insert(0) += 1;
                *expected_bc.entry((b, c)).or_insert(0) += 1;
            }
            execute_sql(&engine, &sql).unwrap();
        }
        engine.checkpoint().unwrap();

        // Update rows in the second half so early batches keep `extra().is_empty()` while later
        // batches share the same dictionary Arc with non-empty `extra()`.
        for i in 0..40i64 {
            let id = 1_500 + i * 31;
            let a = Some(id % 13);
            let b = format!("grp_{:02}", id % 7);
            let old_c = Some(format!("cat_{:02}", id % 10));
            let new_c = Some(format!("fresh_{i:02}"));
            execute_sql(
                &engine,
                &format!(
                    "UPDATE t SET c = '{}' WHERE id = {id}",
                    new_c.as_ref().unwrap()
                ),
            )
            .unwrap();
            let entry = expected_ac.get_mut(&(a, old_c.clone())).unwrap();
            *entry -= 1;
            if *entry == 0 {
                expected_ac.remove(&(a, old_c.clone()));
            }
            *expected_ac.entry((a, new_c.clone())).or_insert(0) += 1;

            let entry_b = expected_bc.get_mut(&(b.clone(), old_c.clone())).unwrap();
            *entry_b -= 1;
            if *entry_b == 0 {
                expected_bc.remove(&(b.clone(), old_c));
            }
            *expected_bc.entry((b, new_c)).or_insert(0) += 1;
        }

        let rows_ac = query_rows(&engine, "SELECT a, c, COUNT(*) FROM t GROUP BY a, c");
        let mut got_ac: BTreeMap<(Option<i64>, Option<String>), i64> = BTreeMap::new();
        for row in rows_ac {
            let a = match &row[0] {
                Value::Null => None,
                Value::Int64(v) => Some(*v),
                other => panic!("unexpected a {other:?}"),
            };
            let c = match &row[1] {
                Value::Null => None,
                Value::Text(s) => Some(s.to_string()),
                other => panic!("unexpected c {other:?}"),
            };
            let Value::Int64(cnt) = &row[2] else {
                panic!("unexpected count {:?}", row[2]);
            };
            got_ac.insert((a, c), *cnt);
        }
        assert_eq!(got_ac, expected_ac, "(a, c) storage={row_storage:?}");

        let rows_bc = query_rows(
            &engine,
            "SELECT b, c, COUNT(*) FROM t WHERE id >= 0 GROUP BY b, c",
        );
        let mut got_bc: BTreeMap<(String, Option<String>), i64> = BTreeMap::new();
        for row in rows_bc {
            let Value::Text(b) = &row[0] else {
                panic!("unexpected b {:?}", row[0]);
            };
            let c = match &row[1] {
                Value::Null => None,
                Value::Text(s) => Some(s.to_string()),
                other => panic!("unexpected c {other:?}"),
            };
            let Value::Int64(cnt) = &row[2] else {
                panic!("unexpected count {:?}", row[2]);
            };
            got_bc.insert((b.to_string(), c), *cnt);
        }
        assert_eq!(got_bc, expected_bc, "(b, c) storage={row_storage:?}");
    }
}

/// Nullable `TEXT` `LIKE` and range predicates across exact 512- and 1,024-row `RANK_SLOTS`
/// multiples after `CHECKPOINT` must not panic on either row or column storage.
#[test]
fn nullable_like_at_rank_slots_multiple_on_both_storages() {
    for row_storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        for n in [512i64, 1024] {
            let vfs = Arc::new(SimVfs::new(4411 + n as u64));
            let cfg = EngineConfig {
                row_storage,
                ..EngineConfig::default()
            };
            let engine = Engine::create(vfs, cfg).unwrap();
            execute_sql(&engine, "CREATE TABLE p (id BIGINT PRIMARY KEY, c TEXT)").unwrap();

            let mut want_a = 0i64;
            for start in (0..n).step_by(256) {
                let mut sql = String::from("INSERT INTO p VALUES ");
                for id in start..start + 256 {
                    if id > start {
                        sql.push(',');
                    }
                    if id == 0 || id == n - 1 {
                        sql.push_str(&format!("({id}, NULL)"));
                    } else if id % 3 == 0 {
                        want_a += 1;
                        sql.push_str(&format!("({id}, 'a_{}')", id % 7));
                    } else {
                        sql.push_str(&format!("({id}, 'b_{}')", id % 7));
                    }
                }
                execute_sql(&engine, &sql).unwrap();
            }
            engine.checkpoint().unwrap();

            assert_eq!(
                query_rows(&engine, "SELECT COUNT(*) FROM p WHERE c LIKE 'a%'"),
                vec![vec![Value::Int64(want_a)]],
                "LIKE storage={row_storage:?} n={n}"
            );
            assert_eq!(
                query_rows(&engine, "SELECT COUNT(*) FROM p WHERE c >= 'a' AND c < 'b'"),
                vec![vec![Value::Int64(want_a)]],
                "range storage={row_storage:?} n={n}"
            );
        }
    }
}

#[test]
fn group_by_an_ordinal_groups_by_the_select_item_it_names() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x0bd1)), EngineConfig::default()).unwrap();
    for sql in [
        "CREATE TABLE gbo (id BIGINT PRIMARY KEY, cat BIGINT, title TEXT, meta JSON)",
        "INSERT INTO gbo VALUES (1, 1, 'A', '{\"tag\": \"x\"}'), (2, 6, 'a', '{\"tag\": \"y\"}'), \
         (3, 2, 'B', '{\"tag\": \"x\"}')",
    ] {
        execute_sql(&engine, sql).unwrap();
    }
    let rows = |sql: &str| query_rows(&engine, sql);
    assert_eq!(
        rows("SELECT cat % 5, COUNT(*) FROM gbo GROUP BY 1 ORDER BY 1"),
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(1)],
        ]
    );
    assert_eq!(
        rows("SELECT COUNT(*), LOWER(title) FROM gbo GROUP BY 2 ORDER BY 2"),
        vec![
            vec![Value::Int64(2), Value::text("a")],
            vec![Value::Int64(1), Value::text("b")],
        ]
    );
    assert_eq!(
        rows("SELECT JSON_TEXT(meta, '$.tag'), COUNT(*) FROM gbo GROUP BY 1 ORDER BY 1"),
        vec![
            vec![Value::text("x"), Value::Int64(2)],
            vec![Value::text("y"), Value::Int64(1)],
        ]
    );
    for (sql, msg) in [
        (
            "SELECT cat FROM gbo GROUP BY 2",
            "GROUP BY position 2 is not in select list",
        ),
        (
            "SELECT cat FROM gbo GROUP BY 0",
            "GROUP BY position 0 is not in select list",
        ),
        (
            "SELECT COUNT(*) FROM gbo GROUP BY 1",
            "aggregate functions are not allowed in GROUP BY",
        ),
    ] {
        let err = execute_sql(&engine, sql).unwrap_err().to_string();
        assert!(err.contains(msg), "{sql}: {err}");
    }
}

/// `HAVING` reads input columns by their names, also where a `SELECT` alias has the same name,
/// and every name inside an aggregate's arguments reads the input; an alias stands in only for
/// a name that is not an input column.
#[test]
fn having_names_read_input_columns_before_select_aliases() {
    let vfs = Arc::new(SimVfs::new(0x4a71));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for sql in [
        "CREATE TABLE hv (id BIGINT PRIMARY KEY, a BIGINT, b TEXT)",
        "INSERT INTO hv VALUES (1, 10, 'x'), (2, 20, 'y'), (3, NULL, 'X'), (4, 10, NULL)",
    ] {
        execute_sql(&engine, sql).unwrap();
    }
    let rows = |sql: &str| query_rows(&engine, sql);
    let i = Value::Int64;
    assert_eq!(
        rows("SELECT a, a * 100 AS b FROM hv GROUP BY a HAVING COUNT(b) = 1 ORDER BY 1 NULLS LAST"),
        vec![
            vec![i(10), i(1000)],
            vec![i(20), i(2000)],
            vec![Value::Null, Value::Null]
        ]
    );
    assert_eq!(
        rows("SELECT a, 'zz' AS b FROM hv GROUP BY a HAVING MIN(b) = 'x' ORDER BY 1"),
        vec![vec![i(10), Value::text("zz")]]
    );
    assert_eq!(
        rows("SELECT a, -a AS id FROM hv GROUP BY a HAVING SUM(id) > 3 ORDER BY 1"),
        vec![vec![i(10), i(-10)]]
    );
    assert_eq!(
        rows("SELECT a, SUM(id) AS id FROM hv GROUP BY a HAVING MAX(id) > 2 ORDER BY 1 NULLS LAST"),
        vec![vec![i(10), i(5)], vec![Value::Null, i(3)]]
    );
    assert_eq!(
        rows("SELECT a, COUNT(*) AS c FROM hv GROUP BY a HAVING c > 1"),
        vec![vec![i(10), i(2)]]
    );
}

/// Aggregate arguments evaluated for a batch are chunked when single values fit the pool, and
/// charged as they are made so a value exceeding the pool limit stops immediately with
/// `MemoryBudgetExceeded` and zero pool leak.
#[test]
fn aggregate_argument_batches_are_charged_to_the_pool() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x6d2)), EngineConfig::default()).unwrap();
    // Chunked wide projection streams 2000 × 10 KiB within a 2 MiB pool.
    for sql in [
        "SELECT COUNT(REPEAT('x', 10000)) FROM generate_series(1, 2000) g",
        "SELECT g % 3, MAX(REPEAT('x', 10000)) FROM generate_series(1, 2000) g GROUP BY 1",
    ] {
        let pool = rizzdb_query::QueryMemoryPool::new(2 * 1024 * 1024);
        {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(&engine, sql, &st)
                .unwrap_or_else(|e| panic!("chunked wide aggregate failed on {sql}: {e}"));
        }
        assert_eq!(pool.used(), 0, "{sql}");
    }
    // A single aggregate argument exceeding the 256 KiB pool must still fail immediately.
    for sql in [
        "SELECT COUNT(REPEAT('x', 400000)) FROM generate_series(1, 4) g",
        "SELECT g % 3, MAX(REPEAT('x', 400000)) FROM generate_series(1, 4) g GROUP BY 1",
    ] {
        let pool = rizzdb_query::QueryMemoryPool::new(256 * 1024);
        let err = {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(&engine, sql, &st)
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{sql}: {err:?}"
        );
        assert_eq!(pool.used(), 0, "{sql}");
    }
}

/// `SUM` of integers is `int8` as described (ADR-0058, amended): a total past `i64` fails with
/// `NumericOverflow` (SQLSTATE 22003) on every execution path, a total that passes `i64` only
/// on the way is exact, and a decimal column's sum stays decimal.
#[test]
fn integer_sums_are_int8_or_overflow() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5a3)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, x BIGINT, d DECIMAL(18, 0))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO s VALUES (1, 1, 9223372036854775807, 7),
            (2, 1, 1, 1), (3, 2, 9223372036854775807, 1), (4, 2, 1, 1), (5, 2, -1, 1)",
    )
    .unwrap();
    for sql in [
        "SELECT SUM(x) FROM s",
        "SELECT SUM(x) FROM s WHERE g = 1",
        "SELECT g, SUM(x) FROM s GROUP BY g",
        "SELECT SUM(x + 0) FROM s WHERE g = 1",
        "SELECT g, SUM(x) + 1 FROM s GROUP BY g",
        "SELECT SUM(a.x) FROM s a JOIN s b ON a.id = b.id WHERE a.g = 1",
        "SELECT id FROM s o WHERE 0 < (SELECT SUM(x) FROM s i WHERE i.g = o.g AND i.g = 1)",
    ] {
        let err = execute_sql(&engine, sql).unwrap_err();
        assert!(matches!(err, Error::NumericOverflow), "{sql}: {err:?}");
    }
    let max = Value::Int64(i64::MAX);
    for sql in [
        "SELECT SUM(x) FROM s WHERE g = 2",
        "SELECT SUM(x + 0) FROM s WHERE g = 2",
        "SELECT SUM(a.x) FROM s a JOIN s b ON a.id = b.id WHERE a.g = 2",
    ] {
        assert_eq!(query_rows(&engine, sql), vec![vec![max.clone()]], "{sql}");
    }
    let rows = query_rows(&engine, "SELECT SUM(d) FROM s WHERE g = 1");
    assert!(
        matches!(&rows[..], [r] if matches!(r[..], [Value::Decimal(d)] if d.units() == 8)),
        "{rows:?}"
    );
}

/// Decimal `*` and `/` values carry the scale their type states, so aggregates, group keys and
/// derived-table columns read them as PostgreSQL computes them (docs/internals/sql-and-types.md): `*` at `s1 + s2`,
/// `/` at 16 fractional digits.
#[test]
fn decimal_products_and_quotients_aggregate_at_their_stated_scale() {
    for storage in ["", " WITH (storage = column)"] {
        let e = Engine::create(Arc::new(SimVfs::new(8102)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!("CREATE TABLE dm (id BIGINT PRIMARY KEY, d NUMERIC(10,2), g BIGINT){storage}"),
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO dm VALUES (1, 99.52, 1), (2, 10.00, 1), (3, 1.25, 2)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE TABLE pr (id BIGINT PRIMARY KEY, price NUMERIC, qty NUMERIC)",
        )
        .unwrap();
        execute_sql(&e, "INSERT INTO pr VALUES (1, 19.99, 3), (2, 5.50, 2)").unwrap();
        let text = |sql: &str| -> Vec<String> {
            query_rows(&e, sql)
                .into_iter()
                .flatten()
                .map(|v| v.format_text().unwrap_or_default())
                .collect()
        };
        assert_eq!(
            text("SELECT d * d FROM dm ORDER BY id"),
            ["9904.2304", "100.0000", "1.5625"]
        );
        assert_eq!(
            text("SELECT max(d * d), sum(d * d), max(1.5 * d) FROM dm"),
            ["9904.2304", "10005.7929", "149.280"]
        );
        assert_eq!(text("SELECT max(d / 3) FROM dm"), ["33.1733333333333333"]);
        assert_eq!(text("SELECT min(d / 7) FROM dm"), ["0.1785714285714286"]);
        assert_eq!(text("SELECT sum(1.5 * 1.5) FROM dm"), ["6.75"]);
        assert_eq!(text("SELECT max(round(d * d, 3)) FROM dm"), ["9904.230"]);
        assert_eq!(
            text("WITH c AS (SELECT d * d AS x FROM dm) SELECT max(x) FROM c"),
            ["9904.2304"]
        );
        assert_eq!(
            text("SELECT d * d, count(*) FROM dm GROUP BY d * d ORDER BY 1"),
            ["1.5625", "1", "100.0000", "1", "9904.2304", "1"]
        );
        assert_eq!(
            text("SELECT d / 4, count(*) FROM dm GROUP BY 1 ORDER BY 1"),
            [
                "0.3125000000000000",
                "1",
                "2.5000000000000000",
                "1",
                "24.8800000000000000",
                "1"
            ]
        );
        let sum = text("SELECT sum(price * qty) FROM pr");
        assert_eq!(sum[0].trim_end_matches('0'), "70.97");
    }
}
