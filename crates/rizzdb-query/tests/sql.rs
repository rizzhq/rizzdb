//! Phase 34 `sqllogictest`-style SQL frontend corpus: DDL, DML, transactions, 3VL predicates,
//! typed literals (`DECIMAL`, `DATE`, `TIMESTAMP`, `JSON`), aggregates, `ORDER BY`/`LIMIT`,
//! `EXPLAIN [LOGICAL]`, all four `JOIN` kinds, 3-way e-shop analytical queries, recursion-depth
//! and type-error guards, and differential checks against `rizzdb-model`.

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    Order, Query, SqlResult, col, count_star, execute_sql, execute_sql_in_txn, execute_sql_query,
    lit, parse_sql, sum,
};
use rizzdb_txn::{Engine, EngineConfig};

fn query_rows(engine: &Engine, sql: &str) -> Vec<Vec<Value>> {
    match execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}")) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

/// Waits until every ordered index on `table` has completed its async background build (`IndexReady`).
fn wait_ordered_indexes_ready(engine: &Engine, table: &str) {
    let ro = engine.begin_read_only();
    let tid = ro
        .table(table)
        .unwrap_or_else(|e| panic!("unknown table {table:?}: {e}"));
    let ids: Vec<_> = ro
        .indexes_of(tid)
        .into_iter()
        .filter(|i| i.is_ordered())
        .map(|i| i.id)
        .collect();
    drop(ro);
    for id in ids {
        engine
            .wait_index_ready(id, std::time::Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("index {id:?} on {table:?} failed to become ready: {e}"));
    }
}

#[test]
fn ddl_dml_transactions_and_typed_literals() {
    let vfs = Arc::new(SimVfs::new(3401));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    assert_eq!(
        execute_sql(
            &engine,
            "CREATE TABLE items (
                id INT PRIMARY KEY,
                name TEXT NOT NULL,
                price DECIMAL(10, 2),
                day DATE,
                created TIMESTAMP,
                active BOOL,
                meta JSON
            )"
        )
        .unwrap(),
        SqlResult::Ddl
    );

    assert_eq!(
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_name ON items USING BITMAP (name)"
        )
        .unwrap(),
        SqlResult::Ddl
    );
    assert_eq!(
        execute_sql(
            &engine,
            "CREATE UNIQUE INDEX idx_items_day ON items USING ORDERED (day)"
        )
        .unwrap(),
        SqlResult::Ddl
    );
    assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());

    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO items VALUES
                (1, 'book''s', DECIMAL '12.50', DATE '2024-10-04', TIMESTAMP '2024-10-04T12:00:00', TRUE, JSON '{\"k\":1}'),
                (2, 'vinyl', DECIMAL '25.00', DATE '2024-10-05', TIMESTAMP '2024-10-05T08:30:00', FALSE, NULL)"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );

    // Partial column list insert (unspecified nullable columns default to NULL).
    assert_eq!(
        execute_sql(&engine, "INSERT INTO items (id, name) VALUES (3, 'poster')").unwrap(),
        SqlResult::Affected(1)
    );

    // Typed literal filtering + IS NOT NULL + comments.
    let rows = query_rows(
        &engine,
        "-- fetch expensive items with a date
         SELECT id, name, price
         FROM items
         WHERE price >= DECIMAL '12.50' AND day IS NOT NULL
         ORDER BY price DESC;",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Int64(2),
                Value::text("vinyl"),
                Value::decimal(2500, 2).unwrap()
            ],
            vec![
                Value::Int64(1),
                Value::text("book's"),
                Value::decimal(1250, 2).unwrap()
            ],
        ]
    );

    // UPDATE and DELETE inside an explicit transaction (and aborted txn rolls back).
    {
        let mut tx = engine.begin();
        assert_eq!(
            execute_sql_in_txn(
                &mut tx,
                "UPDATE items SET price = DECIMAL '99.99' WHERE id = 1"
            )
            .unwrap(),
            SqlResult::Affected(1)
        );
        // Drop without commit -> rolled back.
    }
    assert_eq!(
        query_rows(&engine, "SELECT price FROM items WHERE id = 1"),
        vec![vec![Value::decimal(1250, 2).unwrap()]]
    );

    assert_eq!(
        execute_sql(
            &engine,
            "UPDATE items SET active = TRUE WHERE active IS NULL"
        )
        .unwrap(),
        SqlResult::Affected(1)
    );
    assert_eq!(
        execute_sql(&engine, "DELETE FROM items WHERE id = 2").unwrap(),
        SqlResult::Affected(1)
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM items ORDER BY id ASC"),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );

    // DROP INDEX works cleanly.
    assert_eq!(
        execute_sql(&engine, "DROP INDEX idx_items_name").unwrap(),
        SqlResult::Ddl
    );

    // EXPLAIN and EXPLAIN LOGICAL.
    let SqlResult::Explain(phys) =
        execute_sql(&engine, "EXPLAIN SELECT id, name FROM items WHERE id = 1").unwrap()
    else {
        panic!("expected Explain");
    };
    assert!(phys.contains("RowPointLookup items key=1"), "{phys}");

    let SqlResult::Explain(log) = execute_sql(
        &engine,
        "EXPLAIN LOGICAL SELECT id FROM items WHERE NOT (id < 2)",
    )
    .unwrap() else {
        panic!("expected Explain");
    };
    assert!(log.contains("filters=[(id >= 2)]"), "{log}");
}

#[test]
fn eshop_three_way_joins_and_all_join_kinds_in_sql() {
    let vfs = Arc::new(SimVfs::new(3402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    for ddl in [
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE orders (id INT PRIMARY KEY, customer_id INT NOT NULL, status TEXT NOT NULL)",
        "CREATE TABLE products (id INT PRIMARY KEY, category TEXT NOT NULL)",
        "CREATE TABLE order_lines (id INT PRIMARY KEY, order_id INT NOT NULL, product_id INT NOT NULL, amount INT NOT NULL)",
    ] {
        assert_eq!(execute_sql(&engine, ddl).unwrap(), SqlResult::Ddl);
    }

    execute_sql(
        &engine,
        "INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Carol')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO orders VALUES (10, 1, 'paid'), (11, 1, 'cancelled'), (12, 2, 'paid')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO products VALUES (100, 'books'), (200, 'music'), (300, 'games')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO order_lines VALUES
            (1, 10, 100, 40),
            (2, 10, 200, 15),
            (3, 11, 100, 999),
            (4, 12, 100, 60),
            (5, 12, 300, 25)",
    )
    .unwrap();

    // 3-way INNER JOIN + WHERE + GROUP BY + SUM/COUNT + ORDER BY alias + LIMIT.
    let revenue = query_rows(
        &engine,
        "SELECT p.category AS cat, SUM(ol.amount) AS rev, COUNT(*) AS lines
         FROM orders o
         INNER JOIN order_lines ol ON o.id = ol.order_id
         INNER JOIN products p ON ol.product_id = p.id
         WHERE o.status = 'paid'
         GROUP BY p.category
         ORDER BY rev DESC
         LIMIT 2",
    );
    assert_eq!(
        revenue,
        vec![
            vec![Value::text("books"), Value::Int64(100), Value::Int64(2)],
            vec![Value::text("games"), Value::Int64(25), Value::Int64(1)],
        ]
    );

    // LEFT OUTER JOIN: Carol (id=3) has no orders -> NULL-padded right side.
    let left_join = query_rows(
        &engine,
        "SELECT c.name, o.id AS order_id
         FROM customers c
         LEFT OUTER JOIN orders o ON c.id = o.customer_id AND o.status = 'paid'
         ORDER BY c.name ASC",
    );
    assert_eq!(
        left_join,
        vec![
            vec![Value::text("Alice"), Value::Int64(10)],
            vec![Value::text("Bob"), Value::Int64(12)],
            vec![Value::text("Carol"), Value::Null],
        ]
    );

    // LEFT SEMI JOIN: customers with at least one paid order (each emitted once).
    let semi = query_rows(
        &engine,
        "SELECT c.name
         FROM customers c
         LEFT SEMI JOIN orders o ON c.id = o.customer_id AND o.status = 'paid'
         ORDER BY c.name ASC",
    );
    assert_eq!(
        semi,
        vec![vec![Value::text("Alice")], vec![Value::text("Bob")]]
    );

    // LEFT ANTI JOIN: customers with NO paid order.
    let anti = query_rows(
        &engine,
        "SELECT c.name
         FROM customers c
         LEFT ANTI JOIN orders o ON c.id = o.customer_id AND o.status = 'paid'
         ORDER BY c.name ASC",
    );
    assert_eq!(anti, vec![vec![Value::text("Carol")]]);
}

#[test]
fn sql_matches_reference_model_and_enforces_safety_guards() {
    let vfs = Arc::new(SimVfs::new(3403));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t (id INT PRIMARY KEY, grp TEXT, v INT, f DOUBLE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t VALUES
            (1, 'a', 10, 1.5),
            (2, 'a', NULL, 2.5),
            (3, 'b', -5, NULL),
            (4, NULL, 7, 0.0)",
    )
    .unwrap();

    // Differential against rizzdb-model via programmatic Query.
    let ro = engine.begin_read_only();
    let tid = ro.table("t").unwrap();
    let def = ro.table_def(tid).unwrap();
    let snap = ro.scan(tid).unwrap();

    let sql_rs = execute_sql_query(
        &ro,
        "SELECT grp, COUNT(*), SUM(v) FROM t WHERE v >= -5 OR grp IS NULL GROUP BY grp ORDER BY grp ASC",
    )
    .unwrap();
    let prog = Query::table("t")
        .filter(col("v").ge(lit(-5)).or(col("grp").is_null()))
        .group_by(["grp"])
        .agg(count_star())
        .agg(sum("v"))
        .order_by("grp", Order::Asc);
    let expected = rizzdb_model::query::evaluate(&prog.bind(&def).unwrap(), snap).unwrap();
    rizzdb_model::query::matches(&expected, &sql_rs).unwrap();

    // Recursion depth cap (> 64 nested parentheses is refused cleanly, no stack overflow).
    let deep = format!(
        "SELECT id FROM t WHERE {}id = 1{}",
        "(".repeat(80),
        ")".repeat(80)
    );
    let err = parse_sql(&deep).unwrap_err();
    assert!(
        matches!(err, Error::InvalidQuery { ref message } if message.contains("maximum depth")),
        "unexpected error: {err:?}"
    );

    // Strict typing (no implicit Int64 <-> Float64 comparison).
    let err = execute_sql(&engine, "SELECT id FROM t WHERE id = 1.0").unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }), "{err:?}");

    // Ambiguous unqualified column in self-join is refused.
    let err = execute_sql(&engine, "SELECT id FROM t a INNER JOIN t b ON a.id = b.id").unwrap_err();
    assert!(
        matches!(err, Error::InvalidQuery { ref message } if message.contains("ambiguous")),
        "{err:?}"
    );
}

#[test]
fn phase44_update_arithmetic_expressions() {
    let vfs = Arc::new(SimVfs::new(4401));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE accounts (
            id INT PRIMARY KEY,
            balance INT,
            bonus INT,
            rate DOUBLE
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO accounts VALUES
            (1, 100, 0, 1.5),
            (2, 200, 5, 2.0),
            (3, NULL, 10, NULL)",
    )
    .unwrap();

    // Prepared UPDATE on PK fast path with $1, $2 parameters.
    let transfer =
        rizzdb_query::prepare_sql("UPDATE accounts SET balance = balance + $1 WHERE id = $2")
            .unwrap();
    assert_eq!(
        transfer
            .execute(&engine, &[Value::Int64(-25), Value::Int64(1)])
            .unwrap(),
        SqlResult::Affected(1)
    );
    assert_eq!(
        query_rows(&engine, "SELECT balance FROM accounts WHERE id = 1"),
        vec![vec![Value::Int64(75)]]
    );

    // Operator precedence (* / before + -), parentheses, and cross-column reference.
    // For id=1: balance = 75 -> (75 + 15) * 2 / 3 - 10 = 90 * 2 / 3 - 10 = 50; bonus reads original balance (75) / 5 = 15.
    // For id=2: balance = 200 -> (200 + 15) * 2 / 3 - 10 = 430 / 3 - 10 = 133; bonus = 200 / 5 = 40.
    // For id=3: NULL propagates -> balance = NULL, bonus = NULL.
    assert_eq!(
        execute_sql(
            &engine,
            "UPDATE accounts
             SET balance = (balance + 15) * 2 / 3 - 10,
                 bonus = balance / 5,
                 rate = rate * 2.0 + 0.5"
        )
        .unwrap(),
        SqlResult::Affected(3)
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, balance, bonus, rate FROM accounts ORDER BY id ASC"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(50),
                Value::Int64(15),
                Value::from(3.5_f64)
            ],
            vec![
                Value::Int64(2),
                Value::Int64(133),
                Value::Int64(40),
                Value::from(4.5_f64)
            ],
            vec![Value::Int64(3), Value::Null, Value::Null, Value::Null],
        ]
    );

    // Division by zero and integer overflow fail cleanly with Error::InvalidQuery.
    let err = execute_sql(
        &engine,
        "UPDATE accounts SET balance = balance / 0 WHERE id = 1",
    )
    .unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }), "{err:?}");

    execute_sql(
        &engine,
        &format!("UPDATE accounts SET balance = {} WHERE id = 1", i64::MAX),
    )
    .unwrap();
    let err = execute_sql(
        &engine,
        "UPDATE accounts SET balance = balance + 1 WHERE id = 1",
    )
    .unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }), "{err:?}");
}

/// A scan of a row-primary table over several runs equals the rows kept by hand: rows
/// written, checkpointed, then updated, deleted and added to in later runs and in the
/// memtable, a column added with a default after the first run, read with a filter on an
/// output column, on a column that is not output, and on the added column.
#[test]
fn a_row_table_scan_over_runs_equals_the_rows_by_hand() {
    let vfs = Arc::new(SimVfs::new(4410));
    let config = EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Lsm,
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs, config).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE r (id INT PRIMARY KEY, a INT, s TEXT, m7 INT, m10 INT, m50 INT, m33 INT)",
    )
    .unwrap();
    // id -> (a, s, c); `c` is the column added later (default 7).
    type Kept = (Option<i64>, String, i64);
    type Keep = Box<dyn Fn(&Kept) -> bool>;
    let mut rows: std::collections::BTreeMap<i64, Kept> = Default::default();
    let insert = |engine: &Engine, ids: std::ops::Range<i64>, with_c: bool| {
        let values: Vec<String> = ids
            .map(|i| {
                let a = if i % 11 == 0 {
                    "NULL".to_owned()
                } else {
                    (i * 13 % 97).to_string()
                };
                let c = if with_c {
                    format!(", {}", i % 5)
                } else {
                    String::new()
                };
                format!(
                    "({i}, {a}, 't{}', {}, {}, {}, {}{c})",
                    i % 4,
                    i % 7,
                    i % 10,
                    i % 50,
                    i % 33
                )
            })
            .collect();
        for chunk in values.chunks(500) {
            execute_sql(
                engine,
                &format!("INSERT INTO r VALUES {}", chunk.join(", ")),
            )
            .unwrap();
        }
    };
    let a_of = |i: i64| (i % 11 != 0).then_some(i * 13 % 97);
    insert(&engine, 0..3000, false);
    for i in 0..3000 {
        rows.insert(i, (a_of(i), format!("t{}", i % 4), 7));
    }
    engine.checkpoint().unwrap();
    execute_sql(&engine, "ALTER TABLE r ADD COLUMN c INT NOT NULL DEFAULT 7").unwrap();
    execute_sql(&engine, "UPDATE r SET a = 1000 WHERE m7 = 3").unwrap();
    execute_sql(&engine, "DELETE FROM r WHERE m10 = 9").unwrap();
    insert(&engine, 3000..4000, true);
    for (i, row) in rows.iter_mut() {
        if i % 7 == 3 {
            row.0 = Some(1000);
        }
    }
    rows.retain(|i, _| i % 10 != 9);
    for i in 3000..4000 {
        rows.insert(i, (a_of(i), format!("t{}", i % 4), i % 5));
    }
    engine.checkpoint().unwrap();
    execute_sql(&engine, "UPDATE r SET s = 'late' WHERE m50 = 1").unwrap();
    execute_sql(&engine, "DELETE FROM r WHERE m33 = 0").unwrap();
    for (i, row) in rows.iter_mut() {
        if i % 50 == 1 {
            row.1 = "late".to_owned();
        }
    }
    rows.retain(|i, _| i % 33 != 0);

    let int = Value::Int64;
    let count =
        |keep: &dyn Fn(&Kept) -> bool| int(rows.values().filter(|r| keep(r)).count() as i64);
    let sum_a = |keep: &dyn Fn(&Kept) -> bool| {
        let kept: Vec<i64> = rows
            .values()
            .filter(|r| keep(r))
            .filter_map(|r| r.0)
            .collect();
        if kept.is_empty() {
            Value::Null
        } else {
            int(kept.iter().sum())
        }
    };
    let cases: Vec<(&str, Keep)> = vec![
        ("", Box::new(|_| true)),
        (" WHERE a >= 50", Box::new(|r| r.0.is_some_and(|a| a >= 50))),
        (" WHERE s = 'late'", Box::new(|r| r.1 == "late")),
        (" WHERE c = 7", Box::new(|r| r.2 == 7)),
        (
            " WHERE c < 3 AND a < 40",
            Box::new(|r| r.2 < 3 && r.0.is_some_and(|a| a < 40)),
        ),
        (" WHERE a > 5000", Box::new(|_| false)),
    ];
    for (filter, keep) in &cases {
        assert_eq!(
            query_rows(&engine, &format!("SELECT COUNT(*), SUM(a) FROM r{filter}")),
            vec![vec![count(keep), sum_a(keep)]],
            "{filter}"
        );
    }
    let want: Vec<Vec<Value>> = rows
        .iter()
        .filter(|(_, r)| r.2 == 7 && r.1 == "late")
        .map(|(i, r)| {
            vec![
                int(*i),
                r.0.map_or(Value::Null, int),
                Value::text(&r.1),
                int(r.2),
            ]
        })
        .collect();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, a, s, c FROM r WHERE c = 7 AND s = 'late' ORDER BY id"
        ),
        want
    );
}

/// A join by one integer key equals the pairs found by hand for every join kind, with build
/// keys that are unique and close together (the dense table), unique and far apart, and
/// repeated; the probe keys hold NULLs, negative values, values no build row has and values
/// at the ends of `i64`.
#[test]
fn joins_by_an_integer_key_equal_the_pairs_by_hand() {
    let null = |k: Option<i64>| k.map_or("NULL".to_owned(), |k| k.to_string());
    let build_keys: [Vec<Option<i64>>; 3] = [
        (-3..=40)
            .filter(|k| k % 7 != 0)
            .map(Some)
            .chain([None])
            .collect(),
        (-3..=40).map(|k| Some(k * 1_000_003)).collect(),
        (0..60).map(|k| Some(k % 13 - 2)).collect(),
    ];
    for (variant, keys) in build_keys.iter().enumerate() {
        let vfs = Arc::new(SimVfs::new(4405 + variant as u64));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
        execute_sql(&engine, "CREATE TABLE d (id INT PRIMARY KEY, k INT)").unwrap();
        execute_sql(&engine, "CREATE TABLE f (id INT PRIMARY KEY, k INT)").unwrap();
        let d: Vec<(i64, Option<i64>)> = (0i64..).zip(keys.iter().copied()).collect();
        let scale = if variant == 1 { 1_000_003 } else { 1 };
        let f: Vec<(i64, Option<i64>)> = (0..400i64)
            .map(|i| {
                let k = match i % 23 {
                    0 => None,
                    1 => Some(i64::MIN + 1),
                    2 => Some(i64::MAX),
                    3 => Some(-1_000_000_000_000),
                    _ => Some((i * 31 % 53 - 6) * scale),
                };
                (i, k)
            })
            .collect();
        for (table, rows) in [("d", &d), ("f", &f)] {
            let values: Vec<String> = rows
                .iter()
                .map(|(id, k)| format!("({id}, {})", null(*k)))
                .collect();
            execute_sql(
                &engine,
                &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
            )
            .unwrap();
        }
        let matches = |k: Option<i64>| -> Vec<i64> {
            d.iter()
                .filter(|(_, dk)| k.is_some() && *dk == k)
                .map(|(id, _)| *id)
                .collect()
        };
        let int = Value::Int64;
        let mut inner = Vec::new();
        let mut left = Vec::new();
        let (mut semi, mut anti) = (Vec::new(), Vec::new());
        for (id, k) in &f {
            let m = matches(*k);
            for b in &m {
                inner.push(vec![int(*id), int(*b)]);
                left.push(vec![int(*id), int(*b)]);
            }
            if m.is_empty() {
                left.push(vec![int(*id), Value::Null]);
                anti.push(vec![int(*id)]);
            } else {
                semi.push(vec![int(*id)]);
            }
        }
        left.sort();
        for (kind, select, order, want) in [
            ("INNER JOIN", "f.id, d.id", "f.id, d.id", &inner),
            ("LEFT OUTER JOIN", "f.id, d.id", "f.id, d.id", &left),
            ("LEFT SEMI JOIN", "f.id", "f.id", &semi),
            ("LEFT ANTI JOIN", "f.id", "f.id", &anti),
        ] {
            let sql = format!("SELECT {select} FROM f {kind} d ON d.k = f.k ORDER BY {order}");
            assert_eq!(&query_rows(&engine, &sql), want, "variant {variant}: {sql}");
        }
        // Aggregated over the join, as a join to a dimension is.
        let total: i64 = inner.len() as i64;
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM f INNER JOIN d ON d.k = f.k"),
            vec![vec![int(total)]],
            "variant {variant}"
        );
    }
}

/// `ORDER BY … LIMIT k` equals the first `k` rows of the sorted table: one and two keys,
/// both directions, keys with ties and NULLs (first ascending), `k` below and above the
/// distinct values.
#[test]
fn top_k_equals_the_head_of_the_sorted_rows() {
    let vfs = Arc::new(SimVfs::new(4409));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id INT PRIMARY KEY, x INT, y INT)").unwrap();
    // More rows than a batch: the later batches meet a full heap (its bound on the first
    // key), with rows that tie with the bound, rows beyond it and NULLs.
    let rows: Vec<(i64, Option<i64>, i64)> = (0..5000i64)
        .map(|i| {
            let x = (i % 17 != 0).then_some((i * 37 % 41 - 20) * if i % 2 == 0 { 1 } else { -3 });
            (i, x, i * 7 % 5)
        })
        .collect();
    let values: Vec<String> = rows
        .iter()
        .map(|(id, x, y)| {
            format!(
                "({id}, {}, {y})",
                x.map_or("NULL".to_owned(), |x| x.to_string())
            )
        })
        .collect();
    for chunk in values.chunks(1000) {
        execute_sql(
            &engine,
            &format!("INSERT INTO t VALUES {}", chunk.join(", ")),
        )
        .unwrap();
    }
    for desc in [false, true] {
        for two in [false, true] {
            let mut sorted = rows.clone();
            sorted.sort_by(|a, b| {
                let o = a.1.cmp(&b.1);
                let o = if desc { o.reverse() } else { o };
                let o = if two { o.then(b.2.cmp(&a.2)) } else { o };
                o.then(a.0.cmp(&b.0))
            });
            for k in [1usize, 3, 10, 64, 499, 4999] {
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

/// Aggregates without GROUP BY fold a batch's columns in place: `COUNT`, `SUM`, `AVG`, `MIN`
/// and `MAX` of integers and floats with and without NULLs, `MIN` / `MAX` of a text, next to
/// a DISTINCT aggregate, under a filter that drops rows, and over no row at all.
#[test]
fn aggregates_without_group_by() {
    let vfs = Arc::new(SimVfs::new(4404));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE m (id INT PRIMARY KEY, y INT NOT NULL, x INT, f FLOAT, s TEXT)",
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
        "CREATE TABLE m (id INT PRIMARY KEY, g TEXT, x INT, f FLOAT, s TEXT)",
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
            "count(distinct x)",
            "sum(distinct x)",
            "avg(distinct x)",
            "count(distinct f)",
            "sum(distinct f)",
            "count(distinct s)",
            "count(distinct g)",
            "min(x)",
            "max(s)",
            "count(x)",
            "sum(x)"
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
fn phase44_in_like_distinct_and_offset() {
    let vfs = Arc::new(SimVfs::new(4402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE products (
            id INT PRIMARY KEY,
            category TEXT,
            name TEXT,
            tag INT
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO products VALUES
            (1, 'books', 'Rust Guide', 10),
            (2, 'books', 'rust_101', 20),
            (3, 'music', 'Český Folk', 10),
            (4, 'music', 'Ambient', 30),
            (5, NULL, '', NULL),
            (6, 'books', NULL, 20)",
    )
    .unwrap();

    // IN and NOT IN with literals, parameters, and 3VL NULL semantics.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE tag IN (10, 30) ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1)],
            vec![Value::Int64(3)],
            vec![Value::Int64(4)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE tag IN (10, NULL) ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );
    // 3VL: x NOT IN (10, NULL) is FALSE for 10 and NULL (unknown) for everything else -> 0 rows.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE tag NOT IN (10, NULL) ORDER BY id ASC"
        ),
        Vec::<Vec<Value>>::new()
    );
    // NOT IN without NULL excludes matching rows AND rows where tag IS NULL.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE tag NOT IN (10, 20) ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(4)]]
    );
    let in_stmt =
        rizzdb_query::prepare_sql("SELECT id FROM products WHERE tag IN ($1, $2) ORDER BY id ASC")
            .unwrap();
    match in_stmt
        .execute(&engine, &[Value::Int64(20), Value::Int64(30)])
        .unwrap()
    {
        SqlResult::Query(rs) => assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int64(2)],
                vec![Value::Int64(4)],
                vec![Value::Int64(6)],
            ]
        ),
        other => panic!("expected Query, got {other:?}"),
    }

    // LIKE and NOT LIKE: %, _, Unicode, empty string, NULL, and $1 parameter.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE name LIKE 'Rust%' ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE name LIKE 'Č_sk%' ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE name LIKE '' ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(5)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE name NOT LIKE '%u%' ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(3)],
            vec![Value::Int64(4)],
            vec![Value::Int64(5)],
        ]
    );
    let like_stmt =
        rizzdb_query::prepare_sql("SELECT id FROM products WHERE name LIKE $1 ORDER BY id ASC")
            .unwrap();
    match like_stmt.execute(&engine, &[Value::text("%10_")]).unwrap() {
        SqlResult::Query(rs) => assert_eq!(rs.to_rows(), vec![vec![Value::Int64(2)]]),
        other => panic!("expected Query, got {other:?}"),
    }
    // LIKE on non-Text column fails with Error::InvalidQuery.
    let err = execute_sql(&engine, "SELECT id FROM products WHERE id LIKE '1%'").unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }), "{err:?}");

    // SELECT DISTINCT (including NULL collapsing) + ORDER BY + LIMIT + OFFSET.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT category FROM products ORDER BY category ASC"
        ),
        vec![
            vec![Value::Null],
            vec![Value::text("books")],
            vec![Value::text("music")],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT category FROM products ORDER BY category ASC LIMIT 1 OFFSET 1"
        ),
        vec![vec![Value::text("books")]]
    );

    // LIMIT + OFFSET pagination (full planner and PreparedSql PK range fast path).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products ORDER BY id ASC LIMIT 2 OFFSET 2"
        ),
        vec![vec![Value::Int64(3)], vec![Value::Int64(4)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM products ORDER BY id ASC OFFSET 4"),
        vec![vec![Value::Int64(5)], vec![Value::Int64(6)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products ORDER BY id ASC LIMIT 2 OFFSET 100"
        ),
        Vec::<Vec<Value>>::new()
    );

    let pk_page = rizzdb_query::prepare_sql(
        "SELECT id, tag FROM products WHERE id >= $1 AND id < $2 ORDER BY id ASC LIMIT 2 OFFSET 1",
    )
    .unwrap();
    match pk_page
        .execute(&engine, &[Value::Int64(2), Value::Int64(6)])
        .unwrap()
    {
        SqlResult::Query(rs) => assert_eq!(
            rs.to_rows(),
            vec![
                vec![Value::Int64(3), Value::Int64(10)],
                vec![Value::Int64(4), Value::Int64(30)],
            ]
        ),
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn phase45_ddl_drop_alter_truncate() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4501));
    let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL, qty INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_name ON items USING BITMAP (name)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 'a', 10), (2, 'b', 20)",
    )
    .unwrap();

    // ALTER TABLE ADD / RENAME / DROP COLUMN.
    assert_eq!(
        execute_sql(
            &engine,
            "ALTER TABLE items ADD COLUMN price INT NOT NULL DEFAULT 5"
        )
        .unwrap(),
        SqlResult::Ddl
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, name, qty, price FROM items ORDER BY id ASC"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::text("a"),
                Value::Int64(10),
                Value::Int64(5)
            ],
            vec![
                Value::Int64(2),
                Value::text("b"),
                Value::Int64(20),
                Value::Int64(5)
            ],
        ]
    );
    assert_eq!(
        execute_sql(
            &engine,
            "ALTER TABLE items RENAME COLUMN price TO unit_price"
        )
        .unwrap(),
        SqlResult::Ddl
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, unit_price FROM items ORDER BY id ASC"),
        vec![
            vec![Value::Int64(1), Value::Int64(5)],
            vec![Value::Int64(2), Value::Int64(5)],
        ]
    );
    assert_eq!(
        execute_sql(&engine, "ALTER TABLE items DROP COLUMN qty").unwrap(),
        SqlResult::Ddl
    );
    assert_eq!(
        query_rows(&engine, "SELECT * FROM items ORDER BY id ASC"),
        vec![
            vec![Value::Int64(1), Value::text("a"), Value::Int64(5)],
            vec![Value::Int64(2), Value::text("b"), Value::Int64(5)],
        ]
    );

    // TRUNCATE inside an aborted transaction rolls back; standalone TRUNCATE empties table.
    {
        let mut tx = engine.begin();
        assert_eq!(
            execute_sql_in_txn(&mut tx, "TRUNCATE TABLE items").unwrap(),
            SqlResult::Affected(2)
        );
    }
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM items"),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        execute_sql(&engine, "TRUNCATE items").unwrap(),
        SqlResult::Affected(2)
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM items"),
        vec![vec![Value::Int64(0)]]
    );

    // Re-insert a row, take an MVCC snapshot, then DROP TABLE (auto-drops idx_items_name).
    execute_sql(&engine, "INSERT INTO items VALUES (10, 'old', 99)").unwrap();
    let old_snap = engine.begin_read_only();

    assert_eq!(
        execute_sql(&engine, "DROP TABLE items").unwrap(),
        SqlResult::Ddl
    );
    // Older snapshot still sees the dropped table.
    assert_eq!(
        execute_sql_query(&old_snap, "SELECT id, name FROM items")
            .unwrap()
            .to_rows(),
        vec![vec![Value::Int64(10), Value::text("old")]]
    );
    drop(old_snap);

    // New queries see UnknownTableName; DROP TABLE IF EXISTS succeeds.
    assert!(matches!(
        execute_sql(&engine, "SELECT * FROM items"),
        Err(Error::UnknownTableName { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, "DROP TABLE items"),
        Err(Error::UnknownTableName { .. })
    ));
    assert_eq!(
        execute_sql(&engine, "DROP TABLE IF EXISTS items").unwrap(),
        SqlResult::Ddl
    );

    // Table name can be reused with a fresh schema and survives engine reopen.
    execute_sql(&engine, "CREATE TABLE items (k INT PRIMARY KEY, v TEXT)").unwrap();
    execute_sql(&engine, "INSERT INTO items VALUES (42, 'reborn')").unwrap();
    engine.close().unwrap();

    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert_eq!(
        query_rows(&reopened, "SELECT k, v FROM items"),
        vec![vec![Value::Int64(42), Value::text("reborn")]]
    );
}

#[test]
fn phase45_having_clause() {
    let vfs = Arc::new(SimVfs::new(4502));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE sales (id INT PRIMARY KEY, region TEXT, amount INT)",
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

#[test]
fn phase46_case_between_arithmetic_and_functions() {
    let vfs = Arc::new(SimVfs::new(4601));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // SELECT without FROM.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT 1 + 2 * 3, -(4 + 1), UPPER('ahoj'), LENGTH('český'), SUBSTR('rizzdb', 1, 4)"
        ),
        vec![vec![
            Value::Int64(7),
            Value::Int64(-5),
            Value::text("AHOJ"),
            Value::Int64(5),
            Value::text("rizz"),
        ]]
    );

    execute_sql(
        &engine,
        "CREATE TABLE orders (
            id INT PRIMARY KEY,
            region TEXT,
            item TEXT,
            qty INT,
            price INT,
            note TEXT
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO orders VALUES
            (1, 'eu', '  Book  ', 3, 20, NULL),
            (2, 'eu', 'Vinyl', 10, 15, 'vip'),
            (3, 'us', 'Poster', 1, 5, ''),
            (4, 'us', 'CD', -2, 10, NULL)",
    )
    .unwrap();

    // BETWEEN and NOT BETWEEN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM orders WHERE qty BETWEEN 1 AND 5 ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM orders WHERE qty NOT BETWEEN 1 AND 5 ORDER BY id ASC"
        ),
        vec![vec![Value::Int64(2)], vec![Value::Int64(4)]]
    );

    // SELECT arithmetic + WHERE arithmetic + searched CASE WHEN + ORDER BY alias.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id,
                    qty * price AS total,
                    CASE
                        WHEN qty * price >= 100 THEN 'large'
                        WHEN qty * price >= 50 THEN 'medium'
                        ELSE 'small'
                    END AS tier
             FROM orders
             WHERE qty * price > 0
             ORDER BY total DESC"
        ),
        vec![
            vec![Value::Int64(2), Value::Int64(150), Value::text("large")],
            vec![Value::Int64(1), Value::Int64(60), Value::text("medium")],
            vec![Value::Int64(3), Value::Int64(5), Value::text("small")],
        ]
    );

    // Simple CASE + scalar functions (COALESCE, NULLIF, ABS, LOWER, TRIM, SUBSTR).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id,
                    CASE region WHEN 'eu' THEN 1 WHEN 'us' THEN 2 END AS code,
                    COALESCE(NULLIF(note, ''), 'none') AS tag,
                    LOWER(TRIM(item)) AS clean,
                    ABS(qty) AS abs_qty
             FROM orders
             ORDER BY id ASC"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(1),
                Value::text("none"),
                Value::text("book"),
                Value::Int64(3)
            ],
            vec![
                Value::Int64(2),
                Value::Int64(1),
                Value::text("vip"),
                Value::text("vinyl"),
                Value::Int64(10)
            ],
            vec![
                Value::Int64(3),
                Value::Int64(2),
                Value::text("none"),
                Value::text("poster"),
                Value::Int64(1)
            ],
            vec![
                Value::Int64(4),
                Value::Int64(2),
                Value::text("none"),
                Value::text("cd"),
                Value::Int64(2)
            ],
        ]
    );

    // Arithmetic over aggregates + computed HAVING + PreparedSql parameter.
    let q = rizzdb_query::prepare_sql(
        "SELECT region, SUM(price) * $1 AS scaled
         FROM orders
         GROUP BY region
         HAVING SUM(price) + 10 > 30
         ORDER BY scaled DESC",
    )
    .unwrap();
    match q.execute(&engine, &[Value::Int64(2)]).unwrap() {
        SqlResult::Query(rs) => assert_eq!(
            rs.to_rows(),
            vec![vec![Value::text("eu"), Value::Int64(70)]]
        ),
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn phase47_ctes_and_subqueries() {
    let vfs = Arc::new(SimVfs::new(4701));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE orders (id INT PRIMARY KEY, customer_id INT, status TEXT, amount INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Carol')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO orders VALUES
            (10, 1, 'paid', 100),
            (11, 1, 'paid', 50),
            (12, 2, 'paid', 200),
            (13, 2, 'cancelled', 999),
            (14, NULL, 'paid', 10)",
    )
    .unwrap();

    // Chained CTEs with explicit column names + JOIN against base table.
    assert_eq!(
        query_rows(
            &engine,
            "WITH paid AS (
                 SELECT customer_id, amount FROM orders WHERE status = 'paid' AND customer_id IS NOT NULL
             ),
             totals (cid, total) AS (
                 SELECT customer_id, SUM(amount) FROM paid GROUP BY customer_id
             )
             SELECT c.name, totals.total
             FROM customers c
             INNER JOIN totals ON c.id = totals.cid
             ORDER BY totals.total DESC"
        ),
        vec![
            vec![Value::text("Bob"), Value::Int64(200)],
            vec![Value::text("Alice"), Value::Int64(150)],
        ]
    );

    // Derived tables in FROM and JOIN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sub.customer_id, sub.cnt
             FROM (
                 SELECT customer_id, COUNT(*) AS cnt
                 FROM orders
                 WHERE customer_id IS NOT NULL
                 GROUP BY customer_id
             ) AS sub
             WHERE sub.cnt >= 2
             ORDER BY sub.customer_id ASC"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(2)],
        ]
    );

    // IN (SELECT ...) and NOT IN (SELECT ...) with empty and NULL 3VL.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT name FROM customers
             WHERE id IN (SELECT customer_id FROM orders WHERE status = 'paid')
             ORDER BY name ASC"
        ),
        vec![vec![Value::text("Alice")], vec![Value::text("Bob")]]
    );
    // 3VL: subquery includes NULL -> NOT IN returns 0 rows.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT name FROM customers
             WHERE id NOT IN (SELECT customer_id FROM orders WHERE status = 'paid')"
        ),
        Vec::<Vec<Value>>::new()
    );
    // Excluding NULLs from subquery -> Carol matches NOT IN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT name FROM customers
             WHERE id NOT IN (SELECT customer_id FROM orders WHERE status = 'paid' AND customer_id IS NOT NULL)"
        ),
        vec![vec![Value::text("Carol")]]
    );
    // Empty IN subquery -> 0 rows; empty NOT IN subquery -> all rows.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM customers WHERE id IN (SELECT customer_id FROM orders WHERE amount > 9999)"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM customers WHERE id NOT IN (SELECT customer_id FROM orders WHERE amount > 9999) ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1)],
            vec![Value::Int64(2)],
            vec![Value::Int64(3)],
        ]
    );

    // EXISTS and NOT EXISTS.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM customers WHERE EXISTS (SELECT id FROM orders WHERE status = 'cancelled')"
        ),
        vec![vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM customers WHERE NOT EXISTS (SELECT id FROM orders WHERE status = 'refunded')"
        ),
        vec![vec![Value::Int64(3)]]
    );

    // Scalar subqueries: 1 row -> value, 0 rows -> NULL, >1 rows -> Error::InvalidQuery.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, amount - (SELECT MIN(amount) FROM orders WHERE status = 'paid') AS above_min
             FROM orders
             WHERE amount = (SELECT MAX(amount) FROM orders WHERE status = 'paid')"
        ),
        vec![vec![Value::Int64(12), Value::Int64(190)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT amount FROM orders WHERE id = 9999) AS missing"
        ),
        vec![vec![Value::Null]]
    );
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT id FROM orders WHERE amount = (SELECT amount FROM orders)"
        ),
        Err(Error::InvalidQuery { .. })
    ));

    // Parameterized CTE via PreparedSql.
    let q = rizzdb_query::prepare_sql(
        "WITH big AS (SELECT customer_id FROM orders WHERE amount >= $1 AND customer_id IS NOT NULL)
         SELECT name FROM customers WHERE id IN (SELECT customer_id FROM big) ORDER BY name ASC",
    )
    .unwrap();
    match q.execute(&engine, &[Value::Int64(150)]).unwrap() {
        SqlResult::Query(rs) => assert_eq!(rs.to_rows(), vec![vec![Value::text("Bob")]]),
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn per_table_storage_ddl_htap_and_reopen() {
    let vfs = Arc::new(SimVfs::new(5401));
    let cfg = EngineConfig::default();

    // Open persistent LSM-default engine, create a column-primary table alongside a row-primary table.
    {
        let engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        assert_eq!(
            execute_sql(
                &engine,
                "CREATE TABLE products (
                    id INT PRIMARY KEY,
                    brand TEXT NOT NULL,
                    price INT NOT NULL
                ) WITH (storage = 'column')"
            )
            .unwrap(),
            SqlResult::Ddl
        );
        assert_eq!(
            execute_sql(
                &engine,
                "CREATE TABLE orders (
                    id INT PRIMARY KEY,
                    product_id INT NOT NULL,
                    qty INT NOT NULL
                ) WITH (storage = 'row')"
            )
            .unwrap(),
            SqlResult::Ddl
        );

        // Verify catalog recorded distinct per-table storage backends.
        {
            let r = engine.begin();
            let prod_def = r.table_def(r.table("products").unwrap()).unwrap();
            let ord_def = r.table_def(r.table("orders").unwrap()).unwrap();
            assert_eq!(prod_def.storage, rizzdb_core::TableStorage::Column);
            assert_eq!(ord_def.storage, rizzdb_core::TableStorage::Lsm);
        }

        // Invalid options / values are rejected.
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad1 (id INT PRIMARY KEY) WITH (storage = 'parquet')"
            ),
            Err(Error::InvalidQuery { .. })
        ));
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad2 (id INT PRIMARY KEY) WITH (compression = 'zstd')"
            ),
            Err(Error::InvalidQuery { .. })
        ));

        // Insert into both tables, create secondary index on column-primary table, and join across them.
        execute_sql(
            &engine,
            "INSERT INTO products VALUES (1, 'Acme', 100), (2, 'Beta', 250), (3, 'Acme', 180)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO orders VALUES (10, 1, 2), (11, 3, 4)").unwrap();
        execute_sql(&engine, "CREATE INDEX idx_brand ON products (brand)").unwrap();
        wait_ordered_indexes_ready(&engine, "products");

        assert_eq!(
            query_rows(
                &engine,
                "SELECT p.brand, SUM(o.qty) AS total_qty
                 FROM orders o
                 JOIN products p ON o.product_id = p.id
                 GROUP BY p.brand"
            ),
            vec![vec![Value::text("Acme"), Value::Int64(6)]]
        );
        engine.close().unwrap();
    }

    // Reopen and verify per-table storage metadata, data, and index queries survive restart.
    {
        let engine = Engine::open(vfs, cfg).unwrap();
        {
            let r = engine.begin();
            assert_eq!(
                r.table_def(r.table("products").unwrap()).unwrap().storage,
                rizzdb_core::TableStorage::Column
            );
            assert_eq!(
                r.table_def(r.table("orders").unwrap()).unwrap().storage,
                rizzdb_core::TableStorage::Lsm
            );
        }
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM products WHERE brand = 'Acme' ORDER BY id ASC"
            ),
            vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT p.id, o.qty FROM orders o JOIN products p ON o.product_id = p.id ORDER BY p.id ASC"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(2)],
                vec![Value::Int64(3), Value::Int64(4)],
            ]
        );
    }
}

#[test]
fn descending_ordered_index_limit_and_unfiltered_pushdown() {
    let vfs = Arc::new(SimVfs::new(5501));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE items (
            id INT PRIMARY KEY,
            cat INT NOT NULL,
            price INT NOT NULL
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
            id INT PRIMARY KEY,
            cat INT NOT NULL,
            price INT NOT NULL,
            rating INT NOT NULL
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

/// Phase 60 (ISS-0033): a small join side against a table joined on its primary key reads that table
/// by key; the results equal the ones computed here (inner either way round, `LEFT` with missing
/// and `NULL` keys, duplicate keys, and more keys than the lookup cap, which scans as before).
#[test]
fn small_side_joins_on_a_primary_key_read_by_key() {
    let vfs = Arc::new(SimVfs::new(6001));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE sales (id INT PRIMARY KEY, item_id INT, qty INT NOT NULL)",
    ] {
        assert_eq!(execute_sql(&engine, ddl).unwrap(), SqlResult::Ddl);
    }
    let items: Vec<String> = (0..3_000).map(|i| format!("({i}, 'item{i}')")).collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO items VALUES {}", items.join(", ")),
    )
    .unwrap();
    // Sale s sells item (s * 7) % 2500 (items 2500..3000 never sold), qty s % 5 + 1; sale 5000
    // has a NULL item and sale 5001 an item that does not exist.
    let mut sales: Vec<String> = (0..5_000)
        .map(|s| format!("({s}, {}, {})", (s * 7) % 2_500, s % 5 + 1))
        .collect();
    sales.push("(5000, NULL, 1)".to_owned());
    sales.push("(5001, 99999, 1)".to_owned());
    execute_sql(
        &engine,
        &format!("INSERT INTO sales VALUES {}", sales.join(", ")),
    )
    .unwrap();

    let mut units = std::collections::BTreeMap::new();
    for s in 0..5_000_i64 {
        *units.entry((s * 7) % 2_500).or_insert(0_i64) += s % 5 + 1;
    }
    let mut ranked: Vec<(i64, i64)> = units.iter().map(|(k, v)| (*k, *v)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top10: Vec<Vec<Value>> = ranked[..10]
        .iter()
        .map(|(id, u)| {
            vec![
                Value::Int64(*id),
                Value::text(&format!("item{id}")),
                Value::Int64(*u),
            ]
        })
        .collect();

    // Small side (10 rows) on the left, items on the right.
    let rows = query_rows(
        &engine,
        "WITH top AS (SELECT item_id, SUM(qty) AS units FROM sales WHERE item_id < 2500 \
         GROUP BY item_id ORDER BY units DESC, item_id ASC LIMIT 10) \
         SELECT i.id, i.name, t.units FROM top t JOIN items i ON i.id = t.item_id \
         ORDER BY t.units DESC, i.id ASC",
    );
    assert_eq!(rows, top10);
    // Items on the left, the small side on the right.
    let rows = query_rows(
        &engine,
        "WITH top AS (SELECT item_id, SUM(qty) AS units FROM sales WHERE item_id < 2500 \
         GROUP BY item_id ORDER BY units DESC, item_id ASC LIMIT 10) \
         SELECT i.id, i.name, t.units FROM items i JOIN top t ON i.id = t.item_id \
         ORDER BY t.units DESC, i.id ASC",
    );
    assert_eq!(rows, top10);
    // LEFT join: duplicate keys, a NULL key and a missing key keep their left rows.
    let rows = query_rows(
        &engine,
        "WITH few AS (SELECT id, item_id FROM sales WHERE id < 4 OR id >= 5000) \
         SELECT f.id, f.item_id, i.name FROM few f LEFT JOIN items i ON i.id = f.item_id \
         ORDER BY f.id",
    );
    let name = |id: i64| Value::text(&format!("item{id}"));
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(0), Value::Int64(0), name(0)],
            vec![Value::Int64(1), Value::Int64(7), name(7)],
            vec![Value::Int64(2), Value::Int64(14), name(14)],
            vec![Value::Int64(3), Value::Int64(21), name(21)],
            vec![Value::Int64(5000), Value::Null, Value::Null],
            vec![Value::Int64(5001), Value::Int64(99999), Value::Null],
        ]
    );
    // More keys than the lookup cap (2 500 distinct items sold): the scan path, same answer.
    let rows = query_rows(
        &engine,
        "WITH sold AS (SELECT item_id, SUM(qty) AS units FROM sales WHERE item_id < 2500 \
         GROUP BY item_id) \
         SELECT COUNT(*) AS n, SUM(t.units) AS u FROM sold t JOIN items i ON i.id = t.item_id",
    );
    assert_eq!(
        rows,
        vec![vec![
            Value::Int64(2_500),
            Value::Int64(units.values().sum())
        ]]
    );
}

/// Phase 62 (ISS-0034): an aggregate over a join streams the probe side batch by batch; the
/// result equals the aggregate computed here, whichever side is the build side, for inner and
/// left joins, `i64` and text keys, `NULL` and unmatched keys and duplicate build keys.
#[test]
fn aggregates_over_streamed_joins_match_brute_force() {
    let vfs = Arc::new(SimVfs::new(6201));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE cats (id INT PRIMARY KEY, name TEXT NOT NULL, code TEXT)",
        "CREATE TABLE lines (id INT PRIMARY KEY, cat_id INT, code TEXT, qty INT NOT NULL)",
    ] {
        assert_eq!(execute_sql(&engine, ddl).unwrap(), SqlResult::Ddl);
    }
    // Category c is named "g{c % 4}" (four groups) with code "k{c % 7}" (duplicate codes).
    let cats: Vec<String> = (0..30)
        .map(|c| format!("({c}, 'g{}', 'k{}')", c % 4, c % 7))
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO cats VALUES {}", cats.join(", ")),
    )
    .unwrap();
    // Line l: category l % 37 (30..37 do not exist), NULL every 11th; code "k{l % 9}".
    let cat_of = |l: i64| (l % 11 != 0).then_some(l % 37);
    let lines: Vec<String> = (0..20_000_i64)
        .map(|l| {
            let cat = cat_of(l).map_or("NULL".to_owned(), |c| c.to_string());
            format!("({l}, {cat}, 'k{}', {})", l % 9, l % 5 + 1)
        })
        .collect();
    for chunk in lines.chunks(5_000) {
        execute_sql(
            &engine,
            &format!("INSERT INTO lines VALUES {}", chunk.join(", ")),
        )
        .unwrap();
    }

    // Inner, both join orders: units per category name.
    let mut inner = std::collections::BTreeMap::new();
    let mut left_nulls = (0_i64, 0_i64);
    for l in 0..20_000_i64 {
        match cat_of(l).filter(|c| *c < 30) {
            Some(c) => {
                let e = inner.entry(format!("g{}", c % 4)).or_insert((0_i64, 0_i64));
                e.0 += 1;
                e.1 += l % 5 + 1;
            }
            None => {
                left_nulls.0 += 1;
                left_nulls.1 += l % 5 + 1;
            }
        }
    }
    let expected: Vec<Vec<Value>> = inner
        .iter()
        .map(|(n, (cnt, units))| vec![Value::text(n), Value::Int64(*cnt), Value::Int64(*units)])
        .collect();
    for sql in [
        "SELECT c.name, COUNT(*), SUM(l.qty) FROM lines l JOIN cats c ON c.id = l.cat_id \
         GROUP BY c.name ORDER BY c.name",
        "SELECT c.name, COUNT(*), SUM(l.qty) FROM cats c JOIN lines l ON c.id = l.cat_id \
         GROUP BY c.name ORDER BY c.name",
    ] {
        assert_eq!(query_rows(&engine, sql), expected, "{sql}");
    }

    // Left: unmatched and NULL-keyed lines form the NULL group.
    let mut expected_left = vec![vec![
        Value::Null,
        Value::Int64(left_nulls.0),
        Value::Int64(left_nulls.1),
    ]];
    expected_left.extend(expected.iter().cloned());
    let mut rows = query_rows(
        &engine,
        "SELECT c.name, COUNT(*), SUM(l.qty) FROM lines l LEFT JOIN cats c ON c.id = l.cat_id \
         GROUP BY c.name",
    );
    rows.sort_by_key(|r| (r[0] != Value::Null, format!("{:?}", r[0])));
    assert_eq!(rows, expected_left);

    // Text keys with duplicates on the build side: every line matches each category of its
    // code (codes k7 and k8 have none).
    let mut per_code = [0_i64; 9];
    for c in 0..30 {
        per_code[c % 7] += 1;
    }
    let (mut cnt, mut units) = (0_i64, 0_i64);
    for l in 0..20_000_i64 {
        let m = per_code[usize::try_from(l % 9).unwrap()];
        cnt += m;
        units += m * (l % 5 + 1);
    }
    let rows = query_rows(
        &engine,
        "SELECT COUNT(*), SUM(l.qty) FROM lines l JOIN cats c ON c.code = l.code",
    );
    assert_eq!(rows, vec![vec![Value::Int64(cnt), Value::Int64(units)]]);
}

/// ADR-0044: `BANDS (...)` on a bitmap index's column creates a banded position with those
/// bounds (one column alone, or among others); bounds that are not ascending values of the
/// column's type, and `BANDS` on an ordered index, are refused.
#[test]
fn create_index_with_bands() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4502));
    let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, cat INT NOT NULL, price INT NOT NULL, \
         made DATE NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_price ON items USING BITMAP (price BANDS (100, 200, 500))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_facets ON items USING BITMAP \
         (cat, made BANDS (DATE '2026-01-01', DATE '2026-07-01'))",
    )
    .unwrap();
    let tx = engine.begin_read_only();
    let t = tx.table("items").unwrap();
    let positions = |name: &str| -> Vec<(u16, Option<Vec<Value>>)> {
        let index = tx
            .indexes_of(t)
            .into_iter()
            .find(|i| i.name == name)
            .unwrap();
        index
            .bitmap_positions()
            .iter()
            .map(|p| {
                (
                    p.column.get(),
                    p.bands.as_ref().map(|b| b.bounds().to_vec()),
                )
            })
            .collect()
    };
    let ints = |v: &[i64]| v.iter().map(|x| Value::Int64(*x)).collect::<Vec<_>>();
    assert_eq!(
        positions("idx_items_price"),
        vec![(2, Some(ints(&[100, 200, 500])))]
    );
    let days = |d: &str| rizzdb_core::DataType::Date.parse_value(d).unwrap();
    assert_eq!(
        positions("idx_items_facets"),
        vec![
            (1, None),
            (3, Some(vec![days("2026-01-01"), days("2026-07-01")]))
        ]
    );
    for bad in [
        "CREATE INDEX b1 ON items USING BITMAP (price BANDS (200, 100))",
        "CREATE INDEX b2 ON items USING BITMAP (price BANDS ('x'))",
        "CREATE INDEX b3 ON items USING BITMAP (made BANDS (5))",
        "CREATE INDEX b4 ON items USING ORDERED (price BANDS (100))",
        "CREATE INDEX b5 ON items USING BITMAP (price BANDS ())",
    ] {
        assert!(execute_sql(&engine, bad).is_err(), "{bad}");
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
                "CREATE TABLE {table} (id INT PRIMARY KEY, grp INT, name TEXT) WITH (storage = '{storage}')"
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
        assert!(plan.contains("Filter (grp < 5)"), "{plan}");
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

/// Statements with very long flat chains do not overflow the stack: `AND`, `OR` and `IN`
/// lists of any length run (their trees are balanced), an arithmetic chain past the cap is
/// refused at parse time.
#[test]
fn very_long_chains_run_or_are_refused() {
    let engine = Engine::create(Arc::new(SimVfs::new(9102)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id INT PRIMARY KEY, v INT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t VALUES (1, 10), (2, 20), (30000, 30)",
    )
    .unwrap();
    let n = 20_000;
    let list: Vec<String> = (2..n).map(|i| i.to_string()).collect();
    let count =
        |filter: String| query_rows(&engine, &format!("SELECT COUNT(*) FROM t WHERE {filter}"));
    assert_eq!(
        count(format!("id IN ({})", list.join(", "))),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        count(format!("v NOT IN ({})", list.join(", "))),
        vec![vec![Value::Int64(0)]]
    );
    let ors: Vec<String> = (2..n).map(|i| format!("id = {i}")).collect();
    assert_eq!(count(ors.join(" OR ")), vec![vec![Value::Int64(1)]]);
    let ands: Vec<String> = (2..n).map(|i| format!("id <> {i}")).collect();
    assert_eq!(count(ands.join(" AND ")), vec![vec![Value::Int64(2)]]);
    // Three-valued logic survives the balancing: a NULL operand anywhere in the chain.
    assert_eq!(
        count("id = 1 OR v = NULL OR id = 2 OR id = 7 OR v = NULL".to_owned()),
        vec![vec![Value::Int64(2)]]
    );
    let sum = |terms: usize| {
        format!(
            "SELECT v + {} FROM t WHERE id = 1",
            vec!["1"; terms].join(" + ")
        )
    };
    assert_eq!(
        query_rows(&engine, &sum(200)),
        vec![vec![Value::Int64(210)]]
    );
    let err = execute_sql(&engine, &sum(100_000)).unwrap_err();
    assert!(err.to_string().contains("chains more than"), "{err}");
    let product = format!("SELECT v * {} FROM t", vec!["1"; 5000].join(" * "));
    assert!(execute_sql(&engine, &product).is_err());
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
                "CREATE TABLE {table} (id INT PRIMARY KEY, a INT, s TEXT) \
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
fn in_lists_equal_the_rows_kept_by_hand() {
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
                "CREATE TABLE {table} (id INT PRIMARY KEY, a INT, s TEXT, f DOUBLE) \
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
        assert!(
            plan.contains("(a IN (1, 2, 3, 4, 7, 9, 12, 40, ... 9 values))"),
            "{plan}"
        );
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

/// A `GROUP BY` of several columns with many groups equals the groups by hand: a text and
/// an integer key (one from each side of a join, and of one table), NULL keys, more rows
/// than a batch, keys that repeat within and across batches, on both storages; and the
/// groups in an order, all of them and the first few.
#[test]
fn group_by_several_columns_with_many_groups_equals_the_groups_by_hand() {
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
                "CREATE TABLE {table} (id INT PRIMARY KEY, k INT, s TEXT, v INT) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE d{table} (id INT PRIMARY KEY, name TEXT) WITH (storage = '{storage}')"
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
            for desc in [false, true] {
                let mut want = rows_of(groups);
                want.sort_by(|a, b| {
                    let by_sum = a[3].cmp(&b[3]);
                    let by_sum = if desc { by_sum.reverse() } else { by_sum };
                    by_sum.then_with(|| a[..2].cmp(&b[..2]))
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

/// A select that only passes the rows of its CTE or derived table through (columns by name,
/// an order, a limit, an offset) runs as one query with the inner one: its rows equal the
/// grouped rows computed by hand, ordered and cut. Covered: all columns and a renamed,
/// reordered subset, a CTE's column list, qualified names, an order by an alias, an inner
/// select with a limit, an order or DISTINCT of its own, an outer filter (not passed
/// through), and the errors of names the table does not have.
#[test]
fn a_select_over_one_cte_or_derived_table_equals_the_rows_by_hand() {
    let vfs = Arc::new(SimVfs::new(4410));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE f (id INT PRIMARY KEY, k INT, v INT)").unwrap();
    let rows: Vec<(i64, Option<i64>, i64)> = (0..3000i64)
        .map(|i| ((i), (i % 29 != 0).then_some(i * 31 % 211), i * 17 % 13 - 4))
        .collect();
    let values: Vec<String> = rows
        .iter()
        .map(|(id, k, v)| {
            format!(
                "({id}, {}, {v})",
                k.map_or("NULL".to_owned(), |k| k.to_string())
            )
        })
        .collect();
    for chunk in values.chunks(1000) {
        execute_sql(
            &engine,
            &format!("INSERT INTO f VALUES {}", chunk.join(", ")),
        )
        .unwrap();
    }
    // Per key (NULL is a group): the rows and the sum.
    let mut groups: std::collections::BTreeMap<Option<i64>, (i64, i64)> = Default::default();
    for (_, k, v) in &rows {
        let g = groups.entry(*k).or_default();
        g.0 += 1;
        g.1 += v;
    }
    let key = |k: &Option<i64>| k.map_or(Value::Null, Value::Int64);
    // Ordered by the sum (descending or not), then the key (NULL first).
    let by_sum = |desc: bool| {
        let mut all: Vec<(Option<i64>, i64, i64)> =
            groups.iter().map(|(k, (n, s))| (*k, *n, *s)).collect();
        all.sort_by(|a, b| {
            let o = a.2.cmp(&b.2);
            (if desc { o.reverse() } else { o }).then(a.0.cmp(&b.0))
        });
        all
    };
    let inner = "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM f GROUP BY k";
    for desc in [false, true] {
        let dir = if desc { "DESC" } else { "ASC" };
        let sorted = by_sum(desc);
        for (limit, offset) in [(1usize, 0usize), (10, 0), (7, 3), (500, 0), (5, 208)] {
            let cut: Vec<&(Option<i64>, i64, i64)> =
                sorted.iter().skip(offset).take(limit).collect();
            let all_columns: Vec<Vec<Value>> = cut
                .iter()
                .map(|(k, n, s)| vec![key(k), Value::Int64(*n), Value::Int64(*s)])
                .collect();
            let sum_and_key: Vec<Vec<Value>> = cut
                .iter()
                .map(|(k, _, s)| vec![Value::Int64(*s), key(k)])
                .collect();
            let tail = format!("LIMIT {limit} OFFSET {offset}");
            for (sql, want) in [
                (
                    format!("WITH t AS ({inner}) SELECT * FROM t ORDER BY s {dir}, k {tail}"),
                    &all_columns,
                ),
                (
                    format!("SELECT * FROM ({inner}) AS d ORDER BY d.s {dir}, d.k {tail}"),
                    &all_columns,
                ),
                (
                    format!(
                        "WITH t AS ({inner}) SELECT t.k, n, t.s FROM t ORDER BY t.s {dir}, k {tail}"
                    ),
                    &all_columns,
                ),
                (
                    format!(
                        "WITH t AS ({inner}) SELECT s AS total, k FROM t ORDER BY total {dir}, k {tail}"
                    ),
                    &sum_and_key,
                ),
                (
                    format!("SELECT d.s, d.k AS key FROM ({inner}) d ORDER BY s {dir}, key {tail}"),
                    &sum_and_key,
                ),
                (
                    format!(
                        "WITH t (a, b, c) AS ({inner}) SELECT c, a FROM t ORDER BY c {dir}, a {tail}"
                    ),
                    &sum_and_key,
                ),
                (
                    format!(
                        "WITH t (a, b, c) AS (SELECT k, COUNT(*), SUM(v) FROM f GROUP BY k) \
                         SELECT c, a FROM t ORDER BY c {dir}, a {tail}"
                    ),
                    &sum_and_key,
                ),
                (
                    format!(
                        "WITH t (a, b, c) AS (SELECT k, COUNT(*), SUM(v) FROM f GROUP BY k) \
                         SELECT * FROM t ORDER BY c {dir}, a {tail}"
                    ),
                    &all_columns,
                ),
            ] {
                assert_eq!(&query_rows(&engine, &sql), want, "{sql}");
            }
        }
    }
    // Without an order: every group once, whatever the order.
    let mut got = query_rows(&engine, &format!("SELECT s, k FROM ({inner}) AS d"));
    got.sort();
    let mut want: Vec<Vec<Value>> = groups
        .iter()
        .map(|(k, (_, s))| vec![Value::Int64(*s), key(k)])
        .collect();
    want.sort();
    assert_eq!(got, want);
    assert_eq!(
        query_rows(&engine, &format!("SELECT * FROM ({inner}) AS d LIMIT 4")).len(),
        4
    );
    // The inner select's own limit and order come first: the outer one orders its five rows.
    assert_eq!(
        query_rows(
            &engine,
            "WITH t AS (SELECT id FROM f ORDER BY id LIMIT 5) SELECT id FROM t ORDER BY id DESC LIMIT 2"
        ),
        vec![vec![Value::Int64(4)], vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM (SELECT id FROM f WHERE id >= 10 ORDER BY id LIMIT 3 OFFSET 1) d \
             ORDER BY id DESC"
        ),
        vec![
            vec![Value::Int64(13)],
            vec![Value::Int64(12)],
            vec![Value::Int64(11)]
        ]
    );
    // DISTINCT inside, a column of it outside.
    let mut distinct: Vec<i64> = rows.iter().map(|r| r.2).collect();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(
        query_rows(
            &engine,
            "WITH t AS (SELECT DISTINCT v FROM f) SELECT v AS x FROM t ORDER BY x DESC LIMIT 4"
        ),
        distinct
            .iter()
            .rev()
            .take(4)
            .map(|v| vec![Value::Int64(*v)])
            .collect::<Vec<_>>()
    );
    // A plain inner select with a filter, a subset outside.
    let small: Vec<Vec<Value>> = rows
        .iter()
        .filter(|r| r.2 == 8)
        .map(|r| vec![Value::Int64(r.0)])
        .rev()
        .take(6)
        .collect();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM (SELECT id, k, v FROM f WHERE v = 8) AS d ORDER BY id DESC LIMIT 6"
        ),
        small
    );
    // An outer filter is not a pass-through: the groups it keeps, ordered and cut.
    let kept: Vec<Vec<Value>> = by_sum(true)
        .iter()
        .filter(|(_, n, _)| *n >= 15)
        .take(10)
        .map(|(k, n, s)| vec![key(k), Value::Int64(*n), Value::Int64(*s)])
        .collect();
    assert_eq!(
        query_rows(
            &engine,
            &format!(
                "WITH t AS ({inner}) SELECT * FROM t WHERE n >= 15 ORDER BY s DESC, k LIMIT 10"
            )
        ),
        kept
    );
    // Names the table does not have are refused, with or without the pass-through.
    for sql in [
        format!("WITH t AS ({inner}) SELECT v FROM t ORDER BY s LIMIT 3"),
        format!("WITH t AS ({inner}) SELECT k FROM t ORDER BY v LIMIT 3"),
        format!("WITH t AS ({inner}) SELECT f.k FROM t LIMIT 3"),
        format!("WITH t (a, b, c) AS ({inner}) SELECT k FROM t LIMIT 3"),
        format!("WITH t (a, b) AS ({inner}) SELECT a FROM t LIMIT 3"),
    ] {
        assert!(execute_sql(&engine, &sql).is_err(), "{sql}");
    }
}

/// `UPDATE` and `DELETE` by a predicate change the rows a `SELECT` with that filter returns,
/// on a row-primary and a column-primary table, with rows in runs, in the memtable and in the
/// transaction's own writes: by a range of an unindexed column, by an indexed column, by a
/// list, by a predicate over a nullable column, twice over the same rows in one transaction,
/// and without a filter. The rows equal a model's after every statement.
#[test]
fn update_and_delete_by_a_predicate_change_the_rows_a_select_returns() {
    use std::collections::BTreeMap;
    for storage in ["row", "column"] {
        let config = EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Lsm,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(SimVfs::new(12201)), config).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE w (id INT PRIMARY KEY, g INT NOT NULL, a INT, s TEXT NOT NULL) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX w_g ON w (g, id)").unwrap();
        wait_ordered_indexes_ready(&engine, "w");
        // id -> (g, a, s)
        let mut model: BTreeMap<i64, (i64, Option<i64>, String)> = BTreeMap::new();
        let a_of = |i: i64| (i % 9 != 0).then_some(i * 31 % 1000);
        let insert = |tx: &mut rizzdb_txn::Txn<'_>,
                      model: &mut BTreeMap<i64, (i64, Option<i64>, String)>,
                      ids: std::ops::Range<i64>| {
            let values: Vec<String> = ids
                .clone()
                .map(|i| {
                    let a = a_of(i).map_or("NULL".to_owned(), |a| a.to_string());
                    format!("({i}, {}, {a}, 's{}')", i % 20, i % 3)
                })
                .collect();
            execute_sql_in_txn(tx, &format!("INSERT INTO w VALUES {}", values.join(", "))).unwrap();
            for i in ids {
                model.insert(i, (i % 20, a_of(i), format!("s{}", i % 3)));
            }
        };
        let check = |tx: &mut rizzdb_txn::Txn<'_>,
                     model: &BTreeMap<i64, (i64, Option<i64>, String)>,
                     at: &str| {
            let SqlResult::Query(rs) =
                execute_sql_in_txn(tx, "SELECT id, g, a, s FROM w ORDER BY id").unwrap()
            else {
                panic!("a query");
            };
            let expected: Vec<Vec<Value>> = model
                .iter()
                .map(|(id, (g, a, s))| {
                    vec![
                        Value::Int64(*id),
                        Value::Int64(*g),
                        a.map_or(Value::Null, Value::Int64),
                        Value::text(s),
                    ]
                })
                .collect();
            assert_eq!(rs.to_rows(), expected, "{storage}: {at}");
        };
        let affected = |tx: &mut rizzdb_txn::Txn<'_>, sql: &str| match execute_sql_in_txn(tx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
        {
            SqlResult::Affected(n) => n,
            other => panic!("{sql}: {other:?}"),
        };

        let mut tx = engine.begin();
        insert(&mut tx, &mut model, 0..4000);
        tx.commit().unwrap();
        engine.checkpoint().unwrap();
        let mut tx = engine.begin();
        insert(&mut tx, &mut model, 4000..4500);
        tx.commit().unwrap();

        let mut tx = engine.begin();
        // Own rows beside the committed ones.
        insert(&mut tx, &mut model, 4500..4600);
        // A range of an unindexed column (NULL passes no comparison).
        let n = affected(
            &mut tx,
            "UPDATE w SET a = a + 1000 WHERE a >= 100 AND a < 300",
        );
        let mut hit = 0;
        for row in model.values_mut() {
            if row.1.is_some_and(|a| (100..300).contains(&a)) {
                row.1 = row.1.map(|a| a + 1000);
                hit += 1;
            }
        }
        assert_eq!(n, hit, "{storage}");
        check(&mut tx, &model, "a range");
        // The same rows again, now own writes; then an indexed column.
        let n = affected(
            &mut tx,
            "UPDATE w SET s = 'twice' WHERE a >= 1100 AND a < 1300",
        );
        assert_eq!(n, hit, "{storage}");
        for row in model.values_mut() {
            if row.1.is_some_and(|a| (1100..1300).contains(&a)) {
                row.2 = "twice".to_owned();
            }
        }
        check(&mut tx, &model, "the same rows again");
        let n = affected(&mut tx, "UPDATE w SET a = 5 WHERE g = 7");
        assert_eq!(n, model.values().filter(|r| r.0 == 7).count(), "{storage}");
        for row in model.values_mut() {
            if row.0 == 7 {
                row.1 = Some(5);
            }
        }
        check(&mut tx, &model, "an indexed column");
        // A list of keys, a nullable column, a text column.
        let n = affected(&mut tx, "DELETE FROM w WHERE id IN (3, 4001, 4550, 99999)");
        assert_eq!(n, 3, "{storage}");
        for id in [3, 4001, 4550] {
            model.remove(&id);
        }
        let n = affected(&mut tx, "DELETE FROM w WHERE a IS NULL AND g < 10");
        let before = model.len();
        model.retain(|_, r| !(r.1.is_none() && r.0 < 10));
        assert_eq!(n, before - model.len(), "{storage}");
        let n = affected(&mut tx, "DELETE FROM w WHERE s = 'twice' OR g = 19");
        let before = model.len();
        model.retain(|_, r| !(r.2 == "twice" || r.0 == 19));
        assert_eq!(n, before - model.len(), "{storage}");
        check(&mut tx, &model, "deletes");
        // No row passes; an unknown column is an error and changes nothing.
        assert_eq!(affected(&mut tx, "UPDATE w SET a = 1 WHERE a < 0"), 0);
        assert!(execute_sql_in_txn(&mut tx, "DELETE FROM w WHERE nope = 1").is_err());
        check(&mut tx, &model, "nothing");
        tx.commit().unwrap();

        // Committed, and autocommitted statements without a filter.
        let mut tx = engine.begin();
        check(&mut tx, &model, "after the commit");
        drop(tx);
        let SqlResult::Affected(n) = execute_sql(&engine, "UPDATE w SET g = g + 1").unwrap() else {
            panic!("an update");
        };
        assert_eq!(n, model.len(), "{storage}");
        for row in model.values_mut() {
            row.0 += 1;
        }
        let mut tx = engine.begin();
        check(&mut tx, &model, "every row updated");
        drop(tx);
        let SqlResult::Affected(n) = execute_sql(&engine, "DELETE FROM w").unwrap() else {
            panic!("a delete");
        };
        assert_eq!(n, model.len(), "{storage}");
        assert!(
            query_rows(&engine, "SELECT id FROM w").is_empty(),
            "{storage}"
        );
    }
}

/// `LIKE` and `NOT LIKE` pushdown on `TableColumnsScan` drops the predicate from the residual
/// filter and agrees with an unpushed scan across flushed runs, memtable, uncommitted writes,
/// NULLs, and combined range predicates on both row-primary and column-primary tables.
#[test]
fn like_pushdown_matches_row_scan_with_overlay_and_nulls() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(9817)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE docs (id INT PRIMARY KEY, grp INT, body TEXT, tag TEXT) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let mut model: std::collections::BTreeMap<i64, (i64, Option<String>, Option<String>)> =
            std::collections::BTreeMap::new();
        // Flushed rows (mix of PLAIN `body`, DICT `tag`, NULLs, empty strings, UTF-8).
        for batch_start in (0..400i64).step_by(100) {
            let mut vals = Vec::new();
            for i in batch_start..batch_start + 100 {
                let grp = i % 10;
                let body = if i % 11 == 0 {
                    None
                } else if i % 7 == 0 {
                    Some(format!("doc-{i}-kiba-čř"))
                } else if i % 13 == 0 {
                    Some(String::new())
                } else {
                    Some(format!("doc-{i}-plain"))
                };
                let tag = if i % 9 == 0 {
                    None
                } else {
                    Some(format!("tag-{}", i % 5))
                };
                let b_sql = body
                    .as_deref()
                    .map_or("NULL".to_owned(), |s| format!("'{s}'"));
                let t_sql = tag
                    .as_deref()
                    .map_or("NULL".to_owned(), |s| format!("'{s}'"));
                vals.push(format!("({i}, {grp}, {b_sql}, {t_sql})"));
                model.insert(i, (grp, body, tag));
            }
            execute_sql(
                &engine,
                &format!("INSERT INTO docs VALUES {}", vals.join(", ")),
            )
            .unwrap();
            if batch_start == 100 {
                engine.checkpoint_flushing().unwrap();
            }
        }

        // Verify EXPLAIN pushes LIKE into TableColumnsScan with no Filter residual.
        let SqlResult::Explain(plan) = execute_sql(
            &engine,
            "EXPLAIN SELECT COUNT(*) FROM docs WHERE body LIKE '%kiba%'",
        )
        .unwrap() else {
            panic!("expected explain");
        };
        assert!(
            plan.contains("TableColumnsScan docs pushdown=body LIKE '%kiba%'"),
            "{storage}: {plan}"
        );
        assert!(!plan.contains("Filter"), "{storage}: {plan}");

        // Open a transaction with uncommitted insert, update, and delete overlaid on the scan.
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            "INSERT INTO docs VALUES (500, 3, 'own-kiba-new', 'tag-2'), (501, 3, NULL, 'tag-2')",
        )
        .unwrap();
        model.insert(500, (3, Some("own-kiba-new".into()), Some("tag-2".into())));
        model.insert(501, (3, None, Some("tag-2".into())));
        execute_sql_in_txn(
            &mut tx,
            "UPDATE docs SET body = 'updated-kiba' WHERE id = 1",
        )
        .unwrap();
        model.get_mut(&1).unwrap().1 = Some("updated-kiba".into());
        execute_sql_in_txn(&mut tx, "DELETE FROM docs WHERE id = 7").unwrap();
        model.remove(&7);

        type RowPred = fn(&(i64, Option<String>, Option<String>)) -> bool;
        let queries: &[(&str, RowPred)] = &[
            (
                "SELECT id, body FROM docs WHERE body LIKE '%kiba%' ORDER BY id",
                |r| r.1.as_deref().is_some_and(|s| s.contains("kiba")),
            ),
            (
                "SELECT id, body FROM docs WHERE body NOT LIKE '%kiba%' ORDER BY id",
                |r| r.1.as_deref().is_some_and(|s| !s.contains("kiba")),
            ),
            (
                "SELECT id, body FROM docs WHERE grp >= 3 AND body LIKE '%kiba%' ORDER BY id",
                |r| r.0 >= 3 && r.1.as_deref().is_some_and(|s| s.contains("kiba")),
            ),
            (
                "SELECT id, body FROM docs WHERE tag LIKE '%-2' AND body LIKE 'doc-%' ORDER BY id",
                |r| {
                    r.2.as_deref().is_some_and(|s| s.ends_with("-2"))
                        && r.1.as_deref().is_some_and(|s| s.starts_with("doc-"))
                },
            ),
            (
                "SELECT id, body FROM docs WHERE body LIKE '%čř%' ORDER BY id",
                |r| r.1.as_deref().is_some_and(|s| s.contains("čř")),
            ),
            (
                "SELECT id, body FROM docs WHERE body LIKE '' ORDER BY id",
                |r| r.1.as_deref() == Some(""),
            ),
        ];
        for &(sql, pred) in queries {
            let SqlResult::Query(rs) = execute_sql_in_txn(&mut tx, sql).unwrap() else {
                panic!("expected query");
            };
            let got: Vec<(i64, Option<String>)> = rs
                .to_rows()
                .into_iter()
                .map(|r| {
                    let Value::Int64(id) = r[0] else { panic!() };
                    let body = match &r[1] {
                        Value::Null => None,
                        Value::Text(s) => Some(s.to_string()),
                        other => panic!("{other:?}"),
                    };
                    (id, body)
                })
                .collect();
            let want: Vec<(i64, Option<String>)> = model
                .iter()
                .filter(|(_, r)| pred(r))
                .map(|(&id, r)| (id, r.1.clone()))
                .collect();
            assert_eq!(got, want, "{storage}: {sql}");
        }
        tx.commit().unwrap();
    }
}

#[test]
fn predicate_update_and_delete_across_row_and_column_storage_with_indexes_and_overlay() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(1250));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE items (id INT PRIMARY KEY, grp INT NOT NULL, code INT NOT NULL, qty INT NOT NULL, note TEXT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX items_grp ON items (grp)").unwrap();
        execute_sql(&engine, "CREATE UNIQUE INDEX items_code ON items (code)").unwrap();
        assert!(engine.settle(std::time::Duration::from_secs(5)).unwrap());

        let mut tx = engine.begin();
        for i in 1..=60i64 {
            execute_sql_in_txn(
                &mut tx,
                &format!(
                    "INSERT INTO items VALUES ({i}, {}, {}, {}, 'row-{i}')",
                    i % 5,
                    i * 10,
                    i
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        engine.checkpoint_flushing().unwrap();

        // 1. Predicate UPDATE touching a non-indexed column (writes WAL Patch) and a second
        //    statement in the same transaction touching an indexed column + own-write overlay.
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            "INSERT INTO items VALUES (101, 2, 1010, 5, 'own-101')",
        )
        .unwrap();
        let SqlResult::Affected(n) = execute_sql_in_txn(
            &mut tx,
            "UPDATE items SET qty = qty + 10, note = 'patched' WHERE qty <= 15",
        )
        .unwrap() else {
            panic!("expected affected");
        };
        assert_eq!(n, 16, "{storage}: 15 committed + 1 own insert");

        // Follow-up UPDATE on an indexed column of already-patched rows must keep index entries exact.
        let SqlResult::Affected(n2) = execute_sql_in_txn(
            &mut tx,
            "UPDATE items SET grp = 9 WHERE note = 'patched' AND qty >= 20 AND qty <= 25",
        )
        .unwrap() else {
            panic!("expected affected");
        };
        assert_eq!(n2, 6, "{storage}: ids 10..=15");

        // Predicate DELETE covering both committed rows, previously patched rows, and own insert.
        let SqlResult::Affected(del_n) =
            execute_sql_in_txn(&mut tx, "DELETE FROM items WHERE grp = 9 OR id = 101").unwrap()
        else {
            panic!("expected affected");
        };
        assert_eq!(del_n, 7, "{storage}: 6 moved to grp=9 + own insert 101");
        tx.commit().unwrap();

        // Verify via table scan, index scan, and after reopen (WAL Patch + Delete replay).
        drop(engine);
        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        let SqlResult::Query(rs) = execute_sql(
            &reopened,
            "SELECT COUNT(*), SUM(qty) FROM items WHERE note = 'patched'",
        )
        .unwrap() else {
            panic!("expected query");
        };
        // ids 1..=9 remain patched (ids 10..=15 and 101 were deleted): sum(11..=19) = 135.
        assert_eq!(
            rs.to_rows(),
            vec![vec![Value::Int64(9), Value::Int64(135)]],
            "{storage}: reopened patched rows"
        );
        let SqlResult::Query(ix_rs) =
            execute_sql(&reopened, "SELECT COUNT(*) FROM items WHERE grp = 9").unwrap()
        else {
            panic!("expected query");
        };
        assert_eq!(ix_rs.to_rows(), vec![vec![Value::Int64(0)]], "{storage}");

        // Unique violation within one predicate UPDATE batch is rejected cleanly.
        let err = execute_sql(&reopened, "UPDATE items SET code = 9999 WHERE id <= 3");
        assert!(
            matches!(err, Err(Error::UniqueViolation { .. })),
            "{storage}: expected UniqueViolation, got {err:?}"
        );

        // Primary key unchanged succeeds, primary key changed fails.
        let SqlResult::Affected(same_pk) =
            execute_sql(&reopened, "UPDATE items SET id = id WHERE id = 1").unwrap()
        else {
            panic!("expected affected");
        };
        assert_eq!(same_pk, 1, "{storage}");
        let pk_err = execute_sql(&reopened, "UPDATE items SET id = id + 1000 WHERE id = 1");
        assert!(
            matches!(pk_err, Err(Error::PrimaryKeyChanged { .. })),
            "{storage}: expected PrimaryKeyChanged, got {pk_err:?}"
        );

        // Indexed predicate DELETE (empty column projection on OrderedIndex scan).
        let SqlResult::Affected(idx_del) =
            execute_sql(&reopened, "DELETE FROM items WHERE grp = 1").unwrap()
        else {
            panic!("expected affected");
        };
        assert!(idx_del > 0, "{storage}");
        let SqlResult::Query(after_idx_del) =
            execute_sql(&reopened, "SELECT COUNT(*) FROM items WHERE grp = 1").unwrap()
        else {
            panic!("expected query");
        };
        assert_eq!(
            after_idx_del.to_rows(),
            vec![vec![Value::Int64(0)]],
            "{storage}"
        );
    }
}

#[test]
fn create_table_and_index_if_not_exists() {
    let engine = Engine::create(Arc::new(SimVfs::new(7301)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE IF NOT EXISTS items (id INT PRIMARY KEY, cat TEXT NOT NULL, code INT NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 'books', 10, 'hello world')",
    )
    .unwrap();

    // Idempotent second CREATE TABLE IF NOT EXISTS preserves existing rows.
    execute_sql(
        &engine,
        "CREATE TABLE IF NOT EXISTS items (id INT PRIMARY KEY, cat TEXT NOT NULL, code INT NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    let SqlResult::Query(rs) = execute_sql(&engine, "SELECT COUNT(*) FROM items").unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1)]]);

    // Plain CREATE TABLE still errors with TableExists.
    let err = execute_sql(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, x INT NOT NULL)",
    );
    assert!(matches!(err, Err(Error::TableExists { .. })), "{err:?}");

    // Ordered, unique, bitmap, and fulltext CREATE INDEX IF NOT EXISTS are all idempotent.
    for ddl in [
        "CREATE INDEX IF NOT EXISTS idx_cat ON items (cat)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_code ON items (code)",
        "CREATE INDEX IF NOT EXISTS idx_cat_bm ON items USING BITMAP (cat)",
        "CREATE FULLTEXT INDEX IF NOT EXISTS idx_body_ft ON items (body)",
    ] {
        execute_sql(&engine, ddl).unwrap();
        execute_sql(&engine, ddl).unwrap();
    }

    // Plain CREATE INDEX still fails with TableExists.
    let idx_err = execute_sql(&engine, "CREATE INDEX idx_cat ON items (cat)");
    assert!(
        matches!(idx_err, Err(Error::TableExists { .. })),
        "{idx_err:?}"
    );
}

#[test]
fn aggregates_over_scalar_expressions() {
    let engine = Engine::create(Arc::new(SimVfs::new(7302)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE order_items (id INT PRIMARY KEY, cat TEXT NOT NULL, qty INT, unit_price INT, discount INT)",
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
fn limit_pk_lookup_join_handles_chained_joins_order_by_offset_and_tight_budget() {
    let vfs = Arc::new(SimVfs::new(6042));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE products (id INT PRIMARY KEY, sku TEXT NOT NULL, pad TEXT NOT NULL) WITH (storage = 'column')",
        "CREATE TABLE warehouses (id INT PRIMARY KEY, code TEXT NOT NULL)",
        "CREATE TABLE movements (id INT PRIMARY KEY, product_id INT, warehouse_id INT, qty INT NOT NULL) WITH (storage = 'column')",
    ] {
        assert_eq!(execute_sql(&engine, ddl).unwrap(), SqlResult::Ddl);
    }

    // 10,000 products with 200-byte payload (~2.5 MiB raw) so materializing `products` in a
    // hash join would easily exceed the 512 KiB budget tested below.
    let pad = "x".repeat(200);
    for chunk in 0..10 {
        let vals: Vec<String> = (0..1_000)
            .map(|i| {
                let id = chunk * 1_000 + i + 1;
                format!("({id}, 'SKU-{id:05}', '{pad}')")
            })
            .collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO products VALUES {}", vals.join(", ")),
        )
        .unwrap();
    }
    execute_sql(
        &engine,
        "INSERT INTO warehouses VALUES (1, 'PRG-1'), (2, 'FRA-2'), (3, 'AMS-3')",
    )
    .unwrap();

    // 2,500 movements plus 20 trailing rows with orphan/NULL product_ids to test window widening.
    let mut movs: Vec<String> = (1..=2_500)
        .map(|m| format!("({m}, {}, {}, {})", (m * 13) % 10_000 + 1, m % 3 + 1, m))
        .collect();
    for m in 2_501..=2_510 {
        movs.push(format!("({m}, NULL, 1, {m})"));
    }
    for m in 2_511..=2_520 {
        movs.push(format!("({m}, 999999, 2, {m})"));
    }
    execute_sql(
        &engine,
        &format!("INSERT INTO movements VALUES {}", movs.join(", ")),
    )
    .unwrap();

    // 1. 3-way INNER JOIN + ORDER BY m.id DESC + LIMIT 15 OFFSET 5 inside a tight 512 KiB pool.
    //    Rows 2501..=2520 are dropped by INNER JOIN, widening the driving window automatically
    //    and returning exact rows 2495 down to 2481 without scanning `products`.
    let pool = rizzdb_query::QueryMemoryPool::new(512 * 1024);
    let inner_rows = pool
        .run(|| {
            let SqlResult::Query(rs) = execute_sql(
                &engine,
                "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 JOIN products p ON p.id = m.product_id \
                 JOIN warehouses w ON w.id = m.warehouse_id \
                 ORDER BY m.id DESC LIMIT 15 OFFSET 5",
            )?
            else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap();
    let expected_inner: Vec<Vec<Value>> = (2_481..=2_495_i64)
        .rev()
        .map(|m| {
            let pid = (m * 13) % 10_000 + 1;
            let code = match m % 3 + 1 {
                1 => "PRG-1",
                2 => "FRA-2",
                _ => "AMS-3",
            };
            vec![
                Value::Int64(m),
                Value::text(&format!("SKU-{pid:05}")),
                Value::text(code),
            ]
        })
        .collect();
    assert_eq!(inner_rows, expected_inner);

    // 2. LEFT JOIN preserves orphan/NULL trailing rows at the top of ORDER BY m.id DESC.
    let left_rows = pool
        .run(|| {
            let SqlResult::Query(rs) = execute_sql(
                &engine,
                "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 LEFT JOIN products p ON p.id = m.product_id \
                 LEFT JOIN warehouses w ON w.id = m.warehouse_id \
                 ORDER BY m.id DESC LIMIT 5",
            )?
            else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap();
    assert_eq!(
        left_rows,
        vec![
            vec![Value::Int64(2520), Value::Null, Value::text("FRA-2")],
            vec![Value::Int64(2519), Value::Null, Value::text("FRA-2")],
            vec![Value::Int64(2518), Value::Null, Value::text("FRA-2")],
            vec![Value::Int64(2517), Value::Null, Value::text("FRA-2")],
            vec![Value::Int64(2516), Value::Null, Value::text("FRA-2")],
        ]
    );

    // 3. Flipped INNER JOIN (`FROM products p JOIN movements m ... ORDER BY m.id DESC LIMIT 5`)
    //    also stays within the 512 KiB pool and returns exact results.
    let flipped_rows = pool
        .run(|| {
            let SqlResult::Query(rs) = execute_sql(
                &engine,
                "SELECT m.id, p.sku \
                 FROM products p \
                 JOIN movements m ON p.id = m.product_id \
                 ORDER BY m.id DESC LIMIT 5",
            )?
            else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap();
    let expected_flipped: Vec<Vec<Value>> = (2_496..=2_500_i64)
        .rev()
        .map(|m| {
            let pid = (m * 13) % 10_000 + 1;
            vec![Value::Int64(m), Value::text(&format!("SKU-{pid:05}"))]
        })
        .collect();
    assert_eq!(flipped_rows, expected_flipped);

    // 4. Driving table with WHERE filter + 3-way JOIN + LIMIT under tight budget.
    let filtered_rows = pool
        .run(|| {
            let SqlResult::Query(rs) = execute_sql(
                &engine,
                "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 JOIN products p ON p.id = m.product_id \
                 JOIN warehouses w ON w.id = m.warehouse_id \
                 WHERE m.warehouse_id = 3 \
                 ORDER BY m.id DESC LIMIT 4",
            )?
            else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap();
    let expected_filtered: Vec<Vec<Value>> = (1..=2_500_i64)
        .rev()
        .filter(|m| m % 3 + 1 == 3)
        .take(4)
        .map(|m| {
            let pid = (m * 13) % 10_000 + 1;
            vec![
                Value::Int64(m),
                Value::text(&format!("SKU-{pid:05}")),
                Value::text("AMS-3"),
            ]
        })
        .collect();
    assert_eq!(filtered_rows, expected_filtered);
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
                        id INT PRIMARY KEY,
                        cat INT NOT NULL,
                        brand TEXT NOT NULL,
                        in_stock INT NOT NULL,
                        rating INT,
                        tag TEXT,
                        sku TEXT NOT NULL
                    ) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
        }
        // Populate first 300 rows BEFORE creating indexes so online backfill is exercised on DESC keys.
        let mut txn = engine.begin();
        for id in 1..=300_i64 {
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
            let idx_id = engine.begin_read_only().index(idx_name).unwrap();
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

        // 1. Forward mixed-direction pushdown: rating DESC, id ASC -> keep=first(5).
        let q_fwd = "SELECT id, rating FROM items \
                     WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 \
                     ORDER BY rating DESC, id ASC LIMIT 5";
        let plan_fwd = explain(&engine, q_fwd);
        assert!(
            plan_fwd.contains("OrderedIndex idx_cat_mixed") && plan_fwd.contains("keep=first(5)"),
            "storage={storage}: expected idx_cat_mixed keep=first(5), got:\n{plan_fwd}"
        );

        // 2. Exact reverse mixed-direction pushdown: rating ASC, id DESC -> keep=last(5).
        let q_rev = "SELECT id, rating FROM items \
                     WHERE cat = 2 AND brand = 'alpha' AND in_stock = 1 \
                     ORDER BY rating ASC, id DESC LIMIT 5";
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
fn pk_in_list_fast_path_matches_full_planner() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, val INT NOT NULL) WITH (storage = '{storage}')"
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

#[test]
fn order_by_aggregates_ordinals_and_expressions() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(137)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE sales (id INT PRIMARY KEY, grp TEXT NOT NULL, amount INT NOT NULL) WITH (storage = '{storage}')"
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
                "CREATE TABLE items (id INT PRIMARY KEY, cat TEXT NOT NULL, a INT, b INT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&e, "CREATE INDEX idx_a ON items (a)").unwrap();
        execute_sql(&e, "CREATE INDEX idx_b_desc ON items (b DESC)").unwrap();
        execute_sql(&e, "CREATE INDEX idx_cat_b ON items (cat, b DESC)").unwrap();
        let ro = e.begin_read_only();
        let wait_ids: Vec<_> = ["idx_a", "idx_b_desc", "idx_cat_b"]
            .into_iter()
            .map(|n| ro.index(n).expect("index"))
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
                "CREATE TABLE comp (k1 TEXT NOT NULL, k2 INT NOT NULL, v INT, PRIMARY KEY (k1, k2)) WITH (storage = '{storage}')"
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
        // Verify zero rows fetched on the builder API too.
        let ro = e.begin_read_only();
        let bq = Query::table("items")
            .agg(rizzdb_query::min("id"))
            .agg(rizzdb_query::max("b"));
        let (res, trace) = rizzdb_query::execute_traced(&ro, &bq).unwrap();
        assert_eq!(res.to_rows(), vec![vec![int(10), int(200)]]);
        assert_eq!(trace.rows_fetched, 0, "storage={storage} zero row fetches");
    }
}

#[test]
fn leading_in_list_on_ordered_index_sql_and_cost_rule() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(9701)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE ev (id INT PRIMARY KEY, dim INT NOT NULL, region TEXT NOT NULL, ts INT NOT NULL, amt INT NOT NULL) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&e, "CREATE INDEX idx_dim_ts ON ev (dim, ts DESC)").unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_dim_reg_ts ON ev (dim, region, ts DESC)",
        )
        .unwrap();
        let ro = e.begin_read_only();
        let wait_ids: Vec<_> = ["idx_dim_ts", "idx_dim_reg_ts"]
            .into_iter()
            .map(|n| ro.index(n).expect("index"))
            .collect();
        drop(ro);
        for id in wait_ids {
            e.wait_index_ready(id, std::time::Duration::from_secs(10))
                .unwrap();
        }
        // Insert 10,000 rows across 10 dim values (1,000 rows per dim) and checkpoint so run metadata exists.
        for chunk_start in (1..=10_000i64).step_by(500) {
            let vals: Vec<String> = (chunk_start..(chunk_start + 500).min(10_001))
                .map(|i| {
                    let dim = (i % 10) + 1;
                    let reg = if i % 2 == 0 { "eu" } else { "us" };
                    let ts = (i * 7919) % 100_000;
                    let amt = (i * 31) % 1000;
                    format!("({i},{dim},'{reg}',{ts},{amt})")
                })
                .collect();
            execute_sql(&e, &format!("INSERT INTO ev VALUES {}", vals.join(","))).unwrap();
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
        // Check against forced Row scan via builder API.
        let ro = e.begin_read_only();
        let dim_filter = col("dim")
            .eq(lit(2i64))
            .or(col("dim").eq(lit(5i64)))
            .or(col("dim").eq(lit(8i64)));
        let bq1 = Query::table("ev")
            .filter(dim_filter.clone())
            .select(["id", "dim", "ts"])
            .order_by("ts", rizzdb_query::Order::Desc)
            .limit(5);
        let (auto1, trace1) = rizzdb_query::execute_traced(&ro, &bq1).unwrap();
        let row1 = rizzdb_query::execute(
            &ro,
            &bq1.clone().force_access_path(rizzdb_query::AccessPath::Row),
        )
        .unwrap();
        assert_eq!(auto1.to_rows(), row1.to_rows(), "storage={storage} q1");
        assert!(
            trace1.rows_fetched <= 30,
            "storage={storage}: expected bounded per-range fetch, fetched {}",
            trace1.rows_fetched
        );

        // 2. Leading IN + ORDER BY dim DESC, ts DESC LIMIT 5 stops on the first value (dim=8)!
        let bq2 = Query::table("ev")
            .filter(dim_filter)
            .select(["id", "dim", "ts"])
            .order_by("dim", rizzdb_query::Order::Desc)
            .order_by("ts", rizzdb_query::Order::Desc)
            .limit(5);
        let (auto2, trace2) = rizzdb_query::execute_traced(&ro, &bq2).unwrap();
        let row2 = rizzdb_query::execute(
            &ro,
            &bq2.clone().force_access_path(rizzdb_query::AccessPath::Row),
        )
        .unwrap();
        assert_eq!(auto2.to_rows(), row2.to_rows(), "storage={storage} q2");
        assert!(
            trace2.rows_fetched <= 10,
            "storage={storage}: expected stop_across_ranges after first dim, fetched {}",
            trace2.rows_fetched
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
        // (9 of 10 dim values = 9,000 of 10,000 rows) falls back to full scan instead of OrderedIndexIn.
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
        "CREATE TABLE kv (id INT PRIMARY KEY, v INT NOT NULL, note TEXT NOT NULL) WITH (storage = 'row')",
    )
    .unwrap();
    for base in (0..1_000_i64).step_by(200) {
        let vals: Vec<String> = (base..base + 200)
            .map(|i| format!("({i}, {}, 'row-{i:04}-payload-padding')", i * 3))
            .collect();
        execute_sql(&e, &format!("INSERT INTO kv VALUES {}", vals.join(", "))).unwrap();
    }
    let tid = e.begin_read_only().table("kv").unwrap();
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(tid).unwrap();

    // 1. COUNT(*) over PK range: no residual Filter and zero row-tree Bloom probes.
    let count_sql = "SELECT COUNT(*) FROM kv WHERE id BETWEEN 200 AND 799";
    let SqlResult::Explain(plan) = execute_sql(&e, &format!("EXPLAIN {count_sql}")).unwrap() else {
        panic!("expected EXPLAIN");
    };
    assert!(
        plan.contains("RowRangeScan kv range=[200, 799]") && !plan.contains("Filter"),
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
        "CREATE TABLE cpk (a INT NOT NULL, b INT NOT NULL, v INT, PRIMARY KEY (a, b)) WITH (storage = 'row')",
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

/// Outer `WHERE` over a grouped or ungrouped CTE/derived table pushes down into `HAVING` /
/// `WHERE` when sound, and falls back to columnar `VirtualTable` batches (supporting joins,
/// range/text pushdown, `DISTINCT`/`LIMIT` inner queries, and expression safety) otherwise.
#[test]
fn cte_and_derived_filter_pushdown_and_columnar_materialization() {
    let e = Engine::create(Arc::new(SimVfs::new(9721)), EngineConfig::default()).unwrap();
    execute_sql(
        &e,
        "CREATE TABLE f (id INT PRIMARY KEY, k INT NOT NULL, amt INT NOT NULL, tag TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE d (k INT PRIMARY KEY, label TEXT NOT NULL)",
    )
    .unwrap();
    let mut vals = Vec::new();
    for i in 1..=200_i64 {
        let k = i % 25;
        let amt = (i * 13) % 100;
        let tag = if i % 3 == 0 { "alpha" } else { "beta" };
        vals.push(format!("({i}, {k}, {amt}, '{tag}')"));
    }
    execute_sql(&e, &format!("INSERT INTO f VALUES {}", vals.join(", "))).unwrap();
    let dvals: Vec<String> = (0..10_i64).map(|k| format!("({k}, 'lbl-{k}')")).collect();
    execute_sql(&e, &format!("INSERT INTO d VALUES {}", dvals.join(", "))).unwrap();

    // 1. Grouped CTE + derived table with outer WHERE -> inner HAVING, renames, inner HAVING,
    // wildcard, and ORDER BY column outside outer SELECT list.
    let direct = query_rows(
        &e,
        "SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k \
         HAVING COUNT(*) >= 8 AND k > 5 ORDER BY s DESC, k ASC LIMIT 5",
    );
    assert_eq!(direct.len(), 5);
    assert_eq!(
        query_rows(
            &e,
            "WITH t AS (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k) \
             SELECT k, n, s FROM t WHERE n >= 8 AND k > 5 ORDER BY s DESC, k ASC LIMIT 5",
        ),
        direct
    );
    assert_eq!(
        query_rows(
            &e,
            "WITH t(gk, cnt, total) AS (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k) \
             SELECT gk, cnt, total FROM t WHERE cnt >= 8 AND gk > 5 ORDER BY total DESC, gk ASC LIMIT 5",
        ),
        direct
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT sub.k, sub.n, sub.s \
             FROM (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k HAVING SUM(amt) > 0) sub \
             WHERE sub.n >= 8 AND sub.k > 5 ORDER BY sub.s DESC, sub.k ASC LIMIT 5",
        ),
        direct
    );
    assert_eq!(
        query_rows(
            &e,
            "WITH t AS (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k) \
             SELECT * FROM t WHERE n >= 8 AND k > 5 ORDER BY s DESC, k ASC LIMIT 5",
        ),
        direct
    );
    // ORDER BY on an inner column omitted from outer SELECT.
    let expected_kn: Vec<Vec<Value>> = direct
        .iter()
        .map(|r| vec![r[0].clone(), r[1].clone()])
        .collect();
    assert_eq!(
        query_rows(
            &e,
            "WITH t AS (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k) \
             SELECT k, n FROM t WHERE n >= 8 AND k > 5 ORDER BY s DESC, k ASC LIMIT 5",
        ),
        expected_kn
    );

    // 2. Ungrouped CTE with outer WHERE over plain columns + safety fallback for computed
    // expression (division guarded by inner WHERE).
    assert_eq!(
        query_rows(
            &e,
            "WITH t AS (SELECT id, amt FROM f WHERE id <= 100) \
             SELECT id, amt FROM t WHERE amt >= 90 ORDER BY amt DESC, id ASC LIMIT 5",
        ),
        query_rows(
            &e,
            "SELECT id, amt FROM f WHERE id <= 100 AND amt >= 90 ORDER BY amt DESC, id ASC LIMIT 5",
        )
    );
    assert_eq!(
        query_rows(
            &e,
            "WITH t AS (SELECT k, 100 / k AS q FROM f WHERE k <> 0) \
             SELECT COUNT(*) FROM t WHERE q >= 50",
        ),
        query_rows(&e, "SELECT COUNT(*) FROM f WHERE k = 1 OR k = 2")
    );

    // 3. Columnar VirtualTable materialization: JOIN over grouped CTE, DISTINCT inner CTE with
    // outer range + LIKE filter, and LIMIT inner CTE with outer filter.
    let join_got = query_rows(
        &e,
        "WITH t AS (SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM f GROUP BY k) \
         SELECT t.k, d.label, t.n, t.s FROM t JOIN d ON t.k = d.k \
         WHERE t.n >= 8 ORDER BY t.s DESC, t.k ASC",
    );
    assert!(!join_got.is_empty());
    let join_direct = query_rows(
        &e,
        "SELECT f.k, d.label, COUNT(*) AS n, SUM(f.amt) AS s \
         FROM f JOIN d ON f.k = d.k GROUP BY f.k, d.label \
         HAVING COUNT(*) >= 8 ORDER BY s DESC, f.k ASC",
    );
    assert_eq!(join_got, join_direct);

    let distinct_filtered = query_rows(
        &e,
        "WITH t AS (SELECT DISTINCT k, tag FROM f) \
         SELECT k, tag FROM t WHERE k < 5 AND tag LIKE 'al%' ORDER BY k ASC",
    );
    assert_eq!(
        distinct_filtered,
        (0..5_i64)
            .map(|k| vec![Value::Int64(k), Value::text("alpha")])
            .collect::<Vec<_>>()
    );

    let limited_filtered = query_rows(
        &e,
        "WITH t AS (SELECT id, amt FROM f ORDER BY id ASC LIMIT 20) \
         SELECT COUNT(*) FROM t WHERE amt >= 50",
    );
    assert_eq!(
        limited_filtered,
        query_rows(&e, "SELECT COUNT(*) FROM f WHERE id <= 20 AND amt >= 50")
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
                "CREATE TABLE items (id INT PRIMARY KEY, grp INT NOT NULL, tag TEXT NOT NULL, val INT NOT NULL) WITH (storage = '{storage}')"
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
        let tid = ro.table("items").unwrap();
        let ts = ro.snapshot().read_ts;
        let indexes = ro.indexes_of(tid);
        drop(ro);
        e.lsm_compact_all(tid).unwrap();
        for ix in indexes {
            assert!(e.wait_for_index(ix.id, ts, std::time::Duration::from_secs(5)));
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
            plan.contains("RowRangeScan items range=(500, +∞), keep=first(7)")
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
                "CREATE TABLE cpk (a INT NOT NULL, b INT NOT NULL, v INT NOT NULL, PRIMARY KEY (a, b)) WITH (storage = '{storage}')"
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

/// Scalar-expression queries prune `base_stmt` columns instead of running `SELECT *`, split
/// top-level `AND` conjuncts so plain predicates reach indexes/column pushdowns, and push
/// `ORDER BY`/`LIMIT`/`OFFSET` down into `base_stmt` whenever every sort key resolves to a
/// plain base column (with no `post_filter` and no `DISTINCT`).
#[test]
fn expr_eval_pushes_down_pruning_order_limit_and_plain_conjuncts() {
    let e = Engine::create(
        Arc::new(SimVfs::new(9781)),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE products (\
            id INT PRIMARY KEY, \
            cat_id INT NOT NULL, \
            sku TEXT NOT NULL, \
            name TEXT NOT NULL, \
            brand TEXT NOT NULL, \
            price_cents INT NOT NULL, \
            stock INT NOT NULL, \
            description TEXT NOT NULL, \
            tags TEXT NOT NULL\
        )",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE cats (id INT PRIMARY KEY, label TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE INDEX idx_products_stock ON products USING ORDERED (stock, id)",
    )
    .unwrap();
    wait_ordered_indexes_ready(&e, "products");
    execute_sql(
        &e,
        "INSERT INTO cats VALUES (1, 'Audio'), (2, 'Video'), (3, 'Office')",
    )
    .unwrap();

    // Insert 2,000 products with wide description/tags (~1.5 KiB per row -> ~3 MiB full scan)
    // and ~1,000 low-stock rows (`stock <= 10`).
    let wide_desc = "D".repeat(1_024);
    let wide_tags = "T".repeat(512);
    for base in (1..=2_000_i64).step_by(200) {
        let vals: Vec<String> = (base..base + 200)
            .map(|i| {
                let stock = if i % 2 == 0 { i % 11 } else { 20 + (i % 50) };
                let brand = match i % 3 {
                    0 => "Acme",
                    1 => "Beta",
                    _ => "Core",
                };
                let price_cents = 1_000 + (i % 200) * 100;
                format!(
                    "({i}, {}, 'SKU-{i:04}', 'Prod {i}', '{brand}', {price_cents}, {stock}, '{wide_desc}', '{wide_tags}')",
                    (i % 3) + 1
                )
            })
            .collect();
        execute_sql(
            &e,
            &format!("INSERT INTO products VALUES {}", vals.join(", ")),
        )
        .unwrap();
    }
    e.checkpoint_flushing().unwrap();

    // 1. Ordered-index + computed projection under tight 128 KiB budget:
    //    without pushdown this materialized ~1,000 rows x all columns (> 1.5 MiB) and OOMed.
    let low_stock_sql = "SELECT id, sku, name, brand, price_cents / 100 AS price_usd, stock \
                         FROM products \
                         WHERE stock <= 10 \
                         ORDER BY stock ASC, id ASC \
                         LIMIT 25";
    let pool = rizzdb_query::QueryMemoryPool::new(128 * 1024);
    let (low_rows, prof) = rizzdb_core::profile::capture(|| {
        pool.run(|| {
            let SqlResult::Query(rs) = execute_sql(&e, low_stock_sql)? else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap()
    });
    assert_eq!(low_rows.len(), 25);
    assert_eq!(
        prof.counter(rizzdb_core::profile::Counter::RowsFetched),
        25,
        "computed projection must push ORDER BY + LIMIT into idx_products_stock"
    );
    // Verify EXPLAIN ANALYZE shows pruned projection (no description/tags) and keep=first(25).
    let SqlResult::Explain(analyze) =
        execute_sql(&e, &format!("EXPLAIN ANALYZE {low_stock_sql}")).unwrap()
    else {
        panic!("expected EXPLAIN ANALYZE");
    };
    assert!(
        analyze.contains("OrderedIndex idx_products_stock")
            && analyze.contains("keep=first(25)")
            && !analyze.contains("description")
            && !analyze.contains("tags"),
        "expected pruned OrderedIndex keep=first(25):\n{analyze}"
    );
    // Cross-check first row (`stock = 0`, smallest even multiple of 11 is id = 22).
    assert_eq!(low_rows[0][0], Value::Int64(22));
    assert_eq!(low_rows[0][4], Value::Int64((1_000 + 22 * 100) / 100));
    assert_eq!(low_rows[0][5], Value::Int64(0));

    // 2. PK ORDER BY DESC LIMIT 10 composed with computed projection.
    let pk_expr_sql =
        "SELECT id, price_cents / 100 AS price_usd FROM products ORDER BY id DESC LIMIT 10";
    let (pk_rows, prof) = rizzdb_core::profile::capture(|| {
        pool.run(|| {
            let SqlResult::Query(rs) = execute_sql(&e, pk_expr_sql)? else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap()
    });
    assert_eq!(pk_rows.len(), 10);
    assert_eq!(pk_rows[0][0], Value::Int64(2_000));
    assert_eq!(pk_rows[9][0], Value::Int64(1_991));
    assert_eq!(prof.counter(rizzdb_core::profile::Counter::RowsFetched), 10);

    // 3. Aliased base column in ORDER BY, ordinal ORDER BY, OFFSET, and unprojected ORDER BY.
    let aliased_rows = query_rows(
        &e,
        "SELECT id, stock AS s, price_cents / 100 AS price_usd \
         FROM products WHERE stock <= 10 ORDER BY s ASC, 1 ASC LIMIT 5 OFFSET 3",
    );
    assert_eq!(
        aliased_rows,
        low_rows[3..8]
            .iter()
            .map(|r| vec![r[0].clone(), r[5].clone(), r[4].clone()])
            .collect::<Vec<_>>()
    );
    let unprojected_order_rows = query_rows(
        &e,
        "SELECT id, price_cents / 100 AS price_usd \
         FROM products WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 5",
    );
    assert_eq!(
        unprojected_order_rows,
        low_rows[..5]
            .iter()
            .map(|r| vec![r[0].clone(), r[4].clone()])
            .collect::<Vec<_>>()
    );

    // 4. Non-pushdown cases must remain exact:
    //    (a) ORDER BY computed expression alias
    let by_expr = query_rows(
        &e,
        "SELECT id, price_cents / 100 AS price_usd FROM products WHERE id <= 20 ORDER BY price_usd DESC, id ASC LIMIT 3",
    );
    assert_eq!(
        by_expr,
        vec![
            vec![Value::Int64(20), Value::Int64(30)],
            vec![Value::Int64(19), Value::Int64(29)],
            vec![Value::Int64(18), Value::Int64(28)],
        ]
    );
    //    (b) Computed alias shadowing a base column name (`-stock AS stock`)
    let shadowed = query_rows(
        &e,
        "SELECT id, -stock AS stock FROM products WHERE id <= 6 ORDER BY stock ASC, id ASC LIMIT 2",
    );
    assert_eq!(shadowed[0][0], Value::Int64(5)); // id=5 has stock=25 -> -25
    assert_eq!(shadowed[0][1], Value::Int64(-25));
    assert_eq!(shadowed[1][0], Value::Int64(3)); // id=3 has stock=23 -> -23
    assert_eq!(shadowed[1][1], Value::Int64(-23));
    //    (c) DISTINCT + LIMIT
    let distinct_rows = query_rows(
        &e,
        "SELECT DISTINCT stock, price_cents / 10000 AS tier FROM products WHERE stock <= 2 ORDER BY stock ASC, tier ASC LIMIT 3",
    );
    assert_eq!(
        distinct_rows,
        vec![
            vec![Value::Int64(0), Value::Int64(0)],
            vec![Value::Int64(0), Value::Int64(1)],
            vec![Value::Int64(0), Value::Int64(2)],
        ]
    );

    // 5. Mixed AND conjuncts in WHERE: plain conjunct (`stock <= 10`) pushes down to index/scan,
    //    while expression conjunct (`price_cents / 100 >= 200`) filters in post_filter.
    let mixed_sql = "SELECT id, price_cents / 100 AS price_usd, stock \
                     FROM products \
                     WHERE stock <= 10 AND price_cents / 100 >= 200 \
                     ORDER BY stock ASC, id ASC LIMIT 5";
    let SqlResult::Explain(mixed_analyze) =
        execute_sql(&e, &format!("EXPLAIN ANALYZE {mixed_sql}")).unwrap()
    else {
        panic!("expected EXPLAIN ANALYZE");
    };
    assert!(
        mixed_analyze.contains("OrderedIndex idx_products_stock")
            && !mixed_analyze.contains("description")
            && !mixed_analyze.contains("tags"),
        "expected stock <= 10 pushed into idx_products_stock with pruned columns:\n{mixed_analyze}"
    );
    let mixed_rows = query_rows(&e, mixed_sql);
    assert_eq!(mixed_rows.len(), 5);
    assert!(mixed_rows.iter().all(
        |r| matches!((&r[1], &r[2]), (Value::Int64(p), Value::Int64(s)) if *p >= 200 && *s <= 10)
    ));

    // 6. Aggregate over scalar expression (`exec_agg_from_rows`): prunes wide columns and pushes
    //    down plain WHERE conjunct (`stock <= 10`).
    let agg_sql = "SELECT brand, SUM(price_cents * stock) AS inv_val \
                   FROM products \
                   WHERE stock <= 10 AND price_cents / 100 >= 100 \
                   GROUP BY brand ORDER BY brand ASC";
    let SqlResult::Explain(agg_analyze) =
        execute_sql(&e, &format!("EXPLAIN ANALYZE {agg_sql}")).unwrap()
    else {
        panic!("expected EXPLAIN ANALYZE");
    };
    assert!(
        agg_analyze.contains("OrderedIndex idx_products_stock")
            && !agg_analyze.contains("description")
            && !agg_analyze.contains("tags"),
        "expected pruned columns and stock <= 10 pushdown in exec_agg_from_rows:\n{agg_analyze}"
    );
    let agg_rows = query_rows(&e, agg_sql);
    assert_eq!(agg_rows.len(), 3);

    // 7. JOIN with computed projection + ORDER BY + LIMIT pushdown under tight budget.
    let join_sql = "SELECT p.id, p.price_cents / 100 AS price_usd, c.label \
                    FROM products p JOIN cats c ON p.cat_id = c.id \
                    ORDER BY p.id DESC LIMIT 5";
    let join_rows = pool
        .run(|| {
            let SqlResult::Query(rs) = execute_sql(&e, join_sql)? else {
                panic!("expected query");
            };
            Ok(rs.to_rows())
        })
        .unwrap();
    assert_eq!(join_rows.len(), 5);
    assert_eq!(join_rows[0][0], Value::Int64(2_000));
    assert_eq!(join_rows[0][2], Value::text("Office"));
}

/// Single-cursor `index_range_count` answers ungrouped `COUNT(*)` over `OrderedIndex` and
/// `OrderedIndexIn` without fetching rows (including write-set overlay and `LIMIT 0`), while the
/// calibrated unbounded ordered-index cost model switches column-primary wide counts to
/// `TableColumnsScan` and keeps row-primary counts on `OrderedIndex`.
#[test]
fn ordered_index_single_cursor_count_and_cost_crossover() {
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
                "CREATE TABLE inv (id INT PRIMARY KEY, stock INT NOT NULL, price INT NOT NULL) WITH (storage = '{storage}')"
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
        let tid = e.begin_read_only().table("inv").unwrap();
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
fn json_path_operators_typed_extractors_cast_and_expr_group_by() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(4601)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE products (
                    id INT PRIMARY KEY,
                    category TEXT NOT NULL,
                    price INT NOT NULL,
                    specs JSON
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&e, "CREATE INDEX idx_cat ON products (category)").unwrap();
        wait_ordered_indexes_ready(&e, "products");
        execute_sql(
            &e,
            "CREATE TABLE categories (slug TEXT PRIMARY KEY, label TEXT NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO categories VALUES ('laptop', 'Laptops'), ('phone', 'Phones')",
        )
        .unwrap();

        execute_sql(
            &e,
            r#"INSERT INTO products VALUES
                (1, 'laptop', 2000, JSON '{"processor":"M3","ram":16,"weight":1.24,"touch":false,"gpu":{"name":"M3-10","vram":16},"note":null}'),
                (2, 'laptop', 2500, JSON '{"processor":"M3","ram":32,"weight":1.55,"touch":false,"gpu":{"name":"M3-Pro","vram":18}}'),
                (3, 'laptop', 1500, JSON '{"processor":"Intel i7","ram":16,"weight":1.4,"touch":true,"gpu":{"name":"Iris","vram":0}}'),
                (4, 'phone',   999, JSON '{"processor":"A17","ram":"8","weight":0.19,"touch":true,"screen":"6.1"}'),
                (5, 'laptop', 1200, NULL)"#,
        )
        .unwrap();
        e.checkpoint_flushing().unwrap();

        // 1. ->, ->>, chained ->/->>, dot-path sugar, and typed extractors.
        let rows = query_rows(
            &e,
            "SELECT
                id,
                specs->>'processor',
                specs.processor,
                specs->'gpu'->>'name',
                specs.gpu.name,
                JSON_INT(specs, 'ram'),
                JSON_INT(specs, '$.gpu.vram'),
                JSON_FLOAT(specs, 'weight'),
                JSON_BOOL(specs, 'touch'),
                JSON_EXTRACT(specs, 'note')
             FROM products
             ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![
                    Value::Int64(1),
                    Value::text("M3"),
                    Value::text("M3"),
                    Value::text("M3-10"),
                    Value::text("M3-10"),
                    Value::Int64(16),
                    Value::Int64(16),
                    Value::float(1.24),
                    Value::Bool(false),
                    Value::Json(rizzdb_core::Json::parse("null").unwrap()),
                ],
                vec![
                    Value::Int64(2),
                    Value::text("M3"),
                    Value::text("M3"),
                    Value::text("M3-Pro"),
                    Value::text("M3-Pro"),
                    Value::Int64(32),
                    Value::Int64(18),
                    Value::float(1.55),
                    Value::Bool(false),
                    Value::Null,
                ],
                vec![
                    Value::Int64(3),
                    Value::text("Intel i7"),
                    Value::text("Intel i7"),
                    Value::text("Iris"),
                    Value::text("Iris"),
                    Value::Int64(16),
                    Value::Int64(0),
                    Value::float(1.4),
                    Value::Bool(true),
                    Value::Null,
                ],
                vec![
                    Value::Int64(4),
                    Value::text("A17"),
                    Value::text("A17"),
                    Value::Null,
                    Value::Null,
                    Value::Null, // "8" is a JSON string, not a JSON integer
                    Value::Null,
                    Value::float(0.19),
                    Value::Bool(true),
                    Value::Null,
                ],
                vec![
                    Value::Int64(5),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ],
            ],
            "{storage}"
        );

        // 2. Qualified alias dot-path in JOIN (`p.specs.processor`, `p.specs.gpu.name`).
        let joined = query_rows(
            &e,
            "SELECT c.label, p.specs.processor, p.specs.gpu.name
             FROM products p
             JOIN categories c ON c.slug = p.category
             WHERE p.id IN (1, 4)
             ORDER BY p.id",
        );
        assert_eq!(
            joined,
            vec![
                vec![
                    Value::text("Laptops"),
                    Value::text("M3"),
                    Value::text("M3-10"),
                ],
                vec![Value::text("Phones"), Value::text("A17"), Value::Null],
            ],
            "{storage}"
        );

        // 3. CAST(expr AS TYPE) and :: postfix cast (including string-encoded JSON numbers).
        let casted = query_rows(
            &e,
            "SELECT
                id,
                (specs->>'ram')::INT,
                CAST(specs->>'screen' AS FLOAT),
                CAST(specs->'touch' AS BOOL),
                CAST(price AS TEXT),
                CAST(NULL AS INT)
             FROM products
             WHERE id = 4",
        );
        assert_eq!(
            casted,
            vec![vec![
                Value::Int64(4),
                Value::Int64(8),
                Value::float(6.1),
                Value::Bool(true),
                Value::text("999"),
                Value::Null,
            ]],
            "{storage}"
        );
        assert!(
            execute_sql(&e, "SELECT CAST('not-a-number' AS INT)").is_err(),
            "{storage}"
        );
        assert!(
            execute_sql(&e, "SELECT (specs->'gpu')::INT FROM products WHERE id = 1").is_err(),
            "{storage}"
        );

        // 4. WHERE splits pushable plain conjunct (`category = 'laptop'`) from JSON predicate.
        let SqlResult::Explain(plan) = execute_sql(
            &e,
            "EXPLAIN ANALYZE SELECT id FROM products WHERE category = 'laptop' AND specs->>'processor' = 'M3'",
        )
        .unwrap() else {
            panic!("expected explain");
        };
        if storage == "row" {
            assert!(plan.contains("OrderedIndex idx_cat"), "{storage}: {plan}");
        } else {
            assert!(
                plan.contains("OrderedIndex idx_cat")
                    || plan
                        .contains("TableColumnsScan products json_filters=[specs.processor:Text]"),
                "{storage}: {plan}"
            );
        }
        assert!(plan.contains("Rows: 2"), "{storage}: {plan}");

        // 5. GROUP BY JSON expression + HAVING + ORDER BY expression & alias + aggregates over JSON_INT.
        let grouped = query_rows(
            &e,
            "SELECT
                specs->>'processor' AS cpu,
                COUNT(*) AS cnt,
                SUM(JSON_INT(specs, 'ram')) AS total_ram,
                AVG(JSON_FLOAT(specs, 'weight')) AS avg_wt
             FROM products
             WHERE category = 'laptop' AND specs IS NOT NULL
             GROUP BY specs->>'processor'
             HAVING COUNT(*) >= 1
             ORDER BY total_ram DESC, cpu ASC",
        );
        assert_eq!(
            grouped,
            vec![
                vec![
                    Value::text("M3"),
                    Value::Int64(2),
                    Value::Int64(48),
                    Value::float((1.24 + 1.55) / 2.0),
                ],
                vec![
                    Value::text("Intel i7"),
                    Value::Int64(1),
                    Value::Int64(16),
                    Value::float(1.4),
                ],
            ],
            "{storage}"
        );

        // GROUP BY SELECT alias + ORDER BY expression.
        let grouped_alias = query_rows(
            &e,
            "SELECT specs.processor AS cpu, COUNT(*) AS n
             FROM products
             WHERE specs IS NOT NULL
             GROUP BY cpu
             ORDER BY specs.processor ASC",
        );
        assert_eq!(
            grouped_alias,
            vec![
                vec![Value::text("A17"), Value::Int64(1)],
                vec![Value::text("Intel i7"), Value::Int64(1)],
                vec![Value::text("M3"), Value::Int64(2)],
            ],
            "{storage}"
        );

        // GROUP BY / ORDER BY raw JSON is rejected.
        assert!(
            execute_sql(&e, "SELECT specs, COUNT(*) FROM products GROUP BY specs").is_err(),
            "{storage}"
        );
        assert!(
            execute_sql(&e, "SELECT id FROM products ORDER BY specs->'gpu'").is_err(),
            "{storage}"
        );

        // 6. Prepared statement params ($1, $2) and PreparedSql::describe on JSON + CAST + dot-path.
        let prep = rizzdb_query::prepare_sql(
            "SELECT specs.processor, JSON_INT(specs, 'ram') AS ram_gb, (specs->>'weight')::FLOAT AS wt
             FROM products
             WHERE specs.processor = $1 AND JSON_INT(specs, 'ram') >= $2
             ORDER BY id",
        )
        .unwrap();
        let ro = e.begin_read_only();
        let desc = prep.describe(&ro).unwrap();
        assert_eq!(
            desc.param_types,
            vec![
                Some(rizzdb_core::DataType::Text),
                Some(rizzdb_core::DataType::Int64),
            ],
            "{storage}"
        );
        assert_eq!(
            desc.columns,
            Some(vec![
                ("processor".to_owned(), rizzdb_core::DataType::Text),
                ("ram_gb".to_owned(), rizzdb_core::DataType::Int64),
                ("wt".to_owned(), rizzdb_core::DataType::Float64),
            ]),
            "{storage}"
        );
        let rs = prep
            .query(&ro, &[Value::text("M3"), Value::Int64(20)])
            .unwrap();
        assert_eq!(
            rs.to_rows(),
            vec![vec![
                Value::text("M3"),
                Value::Int64(32),
                Value::float(1.55),
            ]],
            "{storage}"
        );
    }
}

#[test]
fn json_shredded_subcolumn_pushdown_zone_pruning_and_overlay() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(4602));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE gadgets (
                    id INT PRIMARY KEY,
                    price INT NOT NULL,
                    specs JSON
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();

        // Populate 400 rows across two flushed runs with distinct `ram` ranges (16..32 vs 64..128)
        // plus residual-only keys (`note`, `tags`) and outer NULLs.
        let mut model: std::collections::BTreeMap<i64, (i64, Option<rizzdb_core::Json>)> =
            std::collections::BTreeMap::new();
        let cpus = ["M3", "M4", "Ryzen 9", "Core Ultra 7"];
        for batch in 0..2 {
            let mut vals = Vec::new();
            for offset in 0..200i64 {
                let id = batch * 200 + offset + 1;
                let price = 1000 + (id % 50) * 25;
                let ram = if batch == 0 {
                    16 + (id % 2) * 16
                } else {
                    64 + (id % 2) * 64
                };
                let cpu = cpus[(id as usize) % cpus.len()];
                let specs = if id % 47 == 0 {
                    None
                } else if id % 29 == 0 {
                    Some(
                        rizzdb_core::Json::parse(&format!(
                            r#"{{"processor":"{cpu}","ram":{ram},"touch":{},"tags":["flagship"],"note":"special-{id}"}}"#,
                            id % 3 == 0
                        ))
                        .unwrap(),
                    )
                } else {
                    Some(
                        rizzdb_core::Json::parse(&format!(
                            r#"{{"processor":"{cpu}","ram":{ram},"touch":{}}}"#,
                            id % 3 == 0
                        ))
                        .unwrap(),
                    )
                };
                let s_sql = specs
                    .as_ref()
                    .map_or("NULL".to_owned(), |j| format!("JSON '{}'", j.as_str()));
                vals.push(format!("({id}, {price}, {s_sql})"));
                model.insert(id, (price, specs));
            }
            execute_sql(
                &engine,
                &format!("INSERT INTO gadgets VALUES {}", vals.join(", ")),
            )
            .unwrap();
            engine.checkpoint_flushing().unwrap();
        }

        // Reopen to verify on-disk Encoding::JsonShredded persistence & reload.
        drop(engine);
        let engine = Engine::open(vfs, EngineConfig::default()).unwrap();

        // Verify EXPLAIN ANALYZE uses JSON subcolumn pushdown (filters + projs) without full JSON.
        let SqlResult::Explain(plan) = execute_sql(
            &engine,
            "EXPLAIN ANALYZE SELECT specs->>'processor' AS cpu, COUNT(*) AS n, SUM(price) AS total
             FROM gadgets
             WHERE JSON_INT(specs, 'ram') >= 64
             GROUP BY specs->>'processor'
             ORDER BY cpu ASC",
        )
        .unwrap() else {
            panic!("expected explain");
        };
        assert!(
            plan.contains("TableColumnsScan gadgets")
                && plan.contains("json_filters=[specs.ram:Int64]")
                && plan.contains("json_projs=[specs.processor:Text]"),
            "{storage}: {plan}"
        );

        // Uncommitted transaction overlay (insert + update + delete) on top of flushed JsonShredded runs.
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            r#"INSERT INTO gadgets VALUES (901, 4000, JSON '{"processor":"M4","ram":128,"touch":true}')"#,
        )
        .unwrap();
        model.insert(
            901,
            (
                4000,
                Some(
                    rizzdb_core::Json::parse(r#"{"processor":"M4","ram":128,"touch":true}"#)
                        .unwrap(),
                ),
            ),
        );
        execute_sql_in_txn(
            &mut tx,
            r#"UPDATE gadgets SET specs = JSON '{"processor":"M4","ram":96,"touch":false}' WHERE id = 1"#,
        )
        .unwrap();
        model.get_mut(&1).unwrap().1 =
            Some(rizzdb_core::Json::parse(r#"{"processor":"M4","ram":96,"touch":false}"#).unwrap());
        execute_sql_in_txn(&mut tx, "DELETE FROM gadgets WHERE id = 205").unwrap();
        model.remove(&205);

        // 1. Grouped aggregate with JSON subcolumn filter + projection.
        let SqlResult::Query(agg_rs) = execute_sql_in_txn(
            &mut tx,
            "SELECT specs->>'processor' AS cpu, COUNT(*) AS n, SUM(price) AS total
             FROM gadgets
             WHERE JSON_INT(specs, 'ram') >= 64
             GROUP BY specs->>'processor'
             ORDER BY cpu ASC",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let mut want_groups: std::collections::BTreeMap<String, (i64, i64)> =
            std::collections::BTreeMap::new();
        for &(price, ref specs) in model.values() {
            if let Some(j) = specs
                && let Value::Int64(ram) = rizzdb_core::json_extract_i64(j, "ram").unwrap()
                && ram >= 64
                && let Value::Text(cpu) = rizzdb_core::json_extract_text(j, "processor").unwrap()
            {
                let e = want_groups.entry(cpu.to_string()).or_insert((0, 0));
                e.0 += 1;
                e.1 += price;
            }
        }
        let want_agg: Vec<Vec<Value>> = want_groups
            .into_iter()
            .map(|(cpu, (cnt, sum))| vec![Value::text(&cpu), Value::Int64(cnt), Value::Int64(sum)])
            .collect();
        assert_eq!(agg_rs.to_rows(), want_agg, "{storage}");

        // 2. Non-aggregate scan with JSON subcolumn filter + residual-only key projection.
        let SqlResult::Query(scan_rs) = execute_sql_in_txn(
            &mut tx,
            "SELECT id, specs->>'processor', JSON_INT(specs, 'ram'), specs->>'note'
             FROM gadgets
             WHERE JSON_INT(specs, 'ram') >= 96 AND JSON_BOOL(specs, 'touch') = true
             ORDER BY id ASC",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let want_scan: Vec<Vec<Value>> = model
            .iter()
            .filter_map(|(&id, (_, specs))| {
                let j = specs.as_ref()?;
                let Value::Int64(ram) = rizzdb_core::json_extract_i64(j, "ram").unwrap() else {
                    return None;
                };
                let Value::Bool(true) = rizzdb_core::json_extract_bool(j, "touch").unwrap() else {
                    return None;
                };
                if ram < 96 {
                    return None;
                }
                Some(vec![
                    Value::Int64(id),
                    rizzdb_core::json_extract_text(j, "processor").unwrap(),
                    Value::Int64(ram),
                    rizzdb_core::json_extract_text(j, "note").unwrap(),
                ])
            })
            .collect();
        assert_eq!(scan_rs.to_rows(), want_scan, "{storage}");

        // 3. Filter on completely out-of-range JSON int returns empty cleanly (zone-pruned).
        let SqlResult::Query(empty_rs) = execute_sql_in_txn(
            &mut tx,
            "SELECT id FROM gadgets WHERE JSON_INT(specs, 'ram') >= 512",
        )
        .unwrap() else {
            panic!("expected query");
        };
        assert!(empty_rs.to_rows().is_empty(), "{storage}");

        tx.commit().unwrap();
    }
}

#[test]
fn json_fulltext_index_searches_json_leaf_strings_across_mutations_and_reopen() {
    let vfs = Arc::new(SimVfs::new(9700));
    {
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE catalog (id INT PRIMARY KEY, name TEXT NOT NULL, specs JSON NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE FULLTEXT INDEX idx_catalog_fts ON catalog (name, specs)",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO catalog VALUES
                (1, 'Apex Book 16', JSON '{"processor":"M4 Max","panel":"OLED 120Hz","nested":{"gpu":"RTX 4090"}}'),
                (2, 'Solstice Cans', JSON '{"driver":"Planar Magnetic","codec":"LDAC"}'),
                (3, 'Kinetix Display', JSON '{"panel":"QD-OLED","resolution":"4K UHD"}')"#,
        )
        .unwrap();

        let hits = engine.fts_search("idx_catalog_fts", "oled", 10).unwrap();
        assert_eq!(hits.total_hits, 2);

        let hits = engine.fts_search("idx_catalog_fts", "4090", 10).unwrap();
        assert_eq!(hits.total_hits, 1);

        // Update JSON and delete a row: FTS stays in sync.
        execute_sql(
            &engine,
            r#"UPDATE catalog SET specs = JSON '{"processor":"M4 Max","panel":"Mini-LED","nested":{"gpu":"Radeon RX"}}' WHERE id = 1"#,
        )
        .unwrap();
        execute_sql(&engine, "DELETE FROM catalog WHERE id = 2").unwrap();

        assert_eq!(
            engine
                .fts_search("idx_catalog_fts", "4090", 10)
                .unwrap()
                .total_hits,
            0
        );
        assert_eq!(
            engine
                .fts_search("idx_catalog_fts", "radeon", 10)
                .unwrap()
                .total_hits,
            1
        );
        assert_eq!(
            engine
                .fts_search("idx_catalog_fts", "planar", 10)
                .unwrap()
                .total_hits,
            0
        );
        assert_eq!(
            engine
                .fts_search("idx_catalog_fts", "oled", 10)
                .unwrap()
                .total_hits,
            1
        );

        engine.checkpoint().unwrap();
        engine.close().unwrap();
    }

    // Reopen and confirm persisted FTS reflects JSON leaf strings.
    let engine = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert_eq!(
        engine
            .fts_search("idx_catalog_fts", "radeon", 10)
            .unwrap()
            .total_hits,
        1
    );
    assert_eq!(
        engine
            .fts_search("idx_catalog_fts", "oled", 10)
            .unwrap()
            .total_hits,
        1
    );
    engine.close().unwrap();
}

#[test]
fn json_bitmap_index_persistence_corruption_recovery_mvcc_and_drop() {
    use rizzdb_log::Vfs as _;
    use rizzdb_query::{FacetPath, FacetQuery, facets};

    let vfs = Arc::new(SimVfs::new(9703));
    {
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE items (id INT PRIMARY KEY, cat INT NOT NULL, specs JSON NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_cat ON items USING BITMAP (cat)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_specs ON items USING BITMAP (specs)",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO items VALUES
                (1, 1, JSON '{"cpu":"M4 Pro","ram":32,"touch":true}'),
                (2, 1, JSON '{"cpu":"M4 Max","ram":64,"touch":false}'),
                (3, 1, JSON '{"cpu":"M4 Pro","ram":16,"touch":true}'),
                (4, 2, JSON '{"driver":"Planar","ohms":32}')"#,
        )
        .unwrap();

        let stats = engine.json_bitmap_stats("idx_items_specs").unwrap();
        assert_eq!(stats.doc_count, 4);
        assert!(stats.path_count >= 5);

        // Hold an older MVCC snapshot across committed mutations.
        let snap1 = engine.begin_read_only();

        execute_sql(
            &engine,
            r#"UPDATE items SET specs = JSON '{"cpu":"Ryzen 9","ram":128,"touch":false}' WHERE id = 1"#,
        )
        .unwrap();
        execute_sql(&engine, "DELETE FROM items WHERE id = 3").unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO items VALUES (5, 1, JSON '{"cpu":"M4 Max","ram":32,"touch":true}')"#,
        )
        .unwrap();

        // Older snapshot still sees the exact pre-mutation counts via JsonBitmap dirty recheck!
        let fq_old = FacetQuery::table("items")
            .count_json("specs", "cpu")
            .count_json("specs", "touch");
        let (bm_old, path_old) = facets(&snap1, &fq_old.clone().force(FacetPath::Bitmap)).unwrap();
        let (sc_old, _) = facets(&snap1, &fq_old.clone().force(FacetPath::Scan)).unwrap();
        assert_eq!(path_old, FacetPath::Bitmap);
        assert_eq!(bm_old.matched, sc_old.matched);
        assert_eq!(bm_old.json_columns, sc_old.json_columns);
        assert_eq!(bm_old.matched, 4);
        assert_eq!(
            bm_old.json_columns[0],
            vec![(Value::text("M4 Max"), 1), (Value::text("M4 Pro"), 2)]
        );
        drop(snap1);

        // Wait for the async scalar bitmap index (`idx_items_cat`) to catch up before forcing
        // `FacetPath::Bitmap` (otherwise tiny-LSM or slow CI runners can observe `NotCovered`).
        {
            let ro = engine.begin_read_only();
            let tid = ro.table("items").unwrap();
            let idxs = ro.indexes_of(tid);
            let ts = ro.snapshot().read_ts;
            drop(ro);
            for idx in idxs {
                if !idx.is_fulltext() && !idx.is_json_bitmap() && !idx.is_ordered() {
                    assert!(engine.wait_for_index(idx.id, ts, std::time::Duration::from_secs(30)));
                }
            }
        }

        let fq = FacetQuery::table("items")
            .select("cat", vec![Value::Int64(1)])
            .count_json("specs", "cpu")
            .count_json("specs", "touch");

        // Uncommitted write overlay in a read-write transaction matches identically on Bitmap/Fetch/Scan.
        let mut wtx = engine.begin();
        execute_sql_in_txn(
            &mut wtx,
            r#"INSERT INTO items VALUES (6, 1, JSON '{"cpu":"M4 Pro","ram":64,"touch":true}')"#,
        )
        .unwrap();
        execute_sql_in_txn(&mut wtx, "DELETE FROM items WHERE id = 2").unwrap();
        let (bm_w, _) = facets(&wtx, &fq.clone().force(FacetPath::Bitmap)).unwrap();
        let (ft_w, _) = facets(&wtx, &fq.clone().force(FacetPath::Fetch)).unwrap();
        let (sc_w, _) = facets(&wtx, &fq.clone().force(FacetPath::Scan)).unwrap();
        assert_eq!(bm_w.matched, sc_w.matched);
        assert_eq!(ft_w.matched, sc_w.matched);
        assert_eq!(bm_w.json_columns, sc_w.json_columns);
        assert_eq!(ft_w.json_columns, sc_w.json_columns);
        drop(wtx);

        engine.checkpoint().unwrap();
        engine.close().unwrap();
    }

    // Verify jbm file exists in VFS and fast reopen works.
    let jbm_name = vfs
        .list()
        .unwrap()
        .into_iter()
        .find(|name| name.ends_with(".jbm"))
        .expect("persisted .jbm file");
    {
        let engine = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
        let ro = engine.begin_read_only();
        let fq = FacetQuery::table("items")
            .select_json("specs", "cpu", vec![Value::text("M4 Max")])
            .count_json("specs", "cpu");
        let (fc, path) = facets(&ro, &fq).unwrap();
        assert_eq!(path, FacetPath::Bitmap);
        assert_eq!(fc.matched, 2);
        assert_eq!(
            fc.json_columns[0],
            vec![(Value::text("M4 Max"), 2), (Value::text("Ryzen 9"), 1)]
        );
        drop(ro);
        engine.close().unwrap();
    }

    // Corrupt .jbm file -> Engine::open automatically rebuilds from table.
    vfs.remove(&jbm_name).unwrap();
    {
        let mut f = vfs.create(&jbm_name).unwrap();
        f.append(b"corrupted-json-bitmap-bytes").unwrap();
        f.sync().unwrap();
    }
    {
        let engine = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
        let ro = engine.begin_read_only();
        let fq = FacetQuery::table("items")
            .select_json("specs", "cpu", vec![Value::text("M4 Max")])
            .count_json("specs", "cpu");
        let (fc, path) = facets(&ro, &fq).unwrap();
        assert_eq!(path, FacetPath::Bitmap);
        assert_eq!(fc.matched, 2);
        assert_eq!(
            fc.json_columns[0],
            vec![(Value::text("M4 Max"), 2), (Value::text("Ryzen 9"), 1)]
        );
        drop(ro);

        // Drop the JSON bitmap index -> .jbm file removed, Scan path still answers identically.
        execute_sql(&engine, "DROP INDEX idx_items_specs").unwrap();
        assert!(!vfs.exists(&jbm_name).unwrap());
        let ro2 = engine.begin_read_only();
        let (fc2, path2) = facets(&ro2, &fq).unwrap();
        assert_eq!(path2, FacetPath::Scan);
        assert_eq!(fc2.matched, 2);
        assert_eq!(fc2.json_columns, fc.json_columns);
        drop(ro2);
        engine.close().unwrap();
    }
}

#[test]
fn json_facets_differential_bitmap_vs_fetch_vs_scan_and_facet_rows() {
    use rizzdb_core::DataType;
    use rizzdb_query::{FacetPath, FacetQuery, Order, col, facet_rows, facets, lit};
    use std::ops::Bound;

    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(9701)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE products (
                    id INT PRIMARY KEY,
                    category_id INT NOT NULL,
                    brand TEXT NOT NULL,
                    in_stock BOOL NOT NULL,
                    price_cents INT NOT NULL,
                    name TEXT NOT NULL,
                    specs JSON NOT NULL
                 ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_cat ON products USING BITMAP (category_id)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_brand ON products USING BITMAP (brand)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_stock ON products USING BITMAP (in_stock)",
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX idx_price ON products (price_cents)").unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_specs ON products USING BITMAP (specs)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE FULLTEXT INDEX idx_fts ON products (name, specs)",
        )
        .unwrap();

        let brands = ["Kinetix", "Solstice", "Nordic", "Vanguard"];
        let cpus = ["M4 Pro", "M4 Max", "Core Ultra 9", "Ryzen AI 9"];
        let rams = ["16 GB", "32 GB", "64 GB"];
        let panels = ["OLED 120Hz", "Mini-LED", "IPS 165Hz"];
        let screens = [13_i64, 14, 15, 16, 17];
        let mut vals = Vec::new();
        for i in 1..=160_i64 {
            let cat = if i <= 120 { 1 } else { 2 };
            let brand = brands[(i as usize) % brands.len()];
            let stock = i % 5 != 0;
            let price = 80_000 + (i % 25) * 10_000;
            let specs = if cat == 1 {
                let cpu = cpus[(i as usize) % cpus.len()];
                let ram = rams[(i as usize / 2) % rams.len()];
                let panel = panels[(i as usize / 3) % panels.len()];
                let screen = screens[(i as usize) % screens.len()];
                let touch = i % 3 == 0;
                format!(
                    r#"{{"processor":"{cpu}","ram":"{ram}","panel":"{panel}","screen_size":{screen},"touchscreen":{touch}}}"#
                )
            } else {
                let codec = if i % 2 == 0 { "LDAC" } else { "AAC" };
                format!(
                    r#"{{"codec":"{codec}","battery_hrs":{}}}"#,
                    20 + (i % 4) * 10
                )
            };
            vals.push(format!(
                "({i}, {cat}, '{brand}', {stock}, {price}, 'Model {i}', JSON '{specs}')"
            ));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO products VALUES {}", vals.join(", ")),
        )
        .unwrap();
        {
            let ro = engine.begin_read_only();
            let tid = ro.table("products").unwrap();
            let idxs = ro.indexes_of(tid);
            let ts = ro.snapshot().read_ts;
            drop(ro);
            for idx in idxs {
                if idx.is_ordered() {
                    engine
                        .wait_index_ready(idx.id, std::time::Duration::from_secs(30))
                        .unwrap();
                } else if !idx.is_fulltext() && !idx.is_json_bitmap() {
                    assert!(engine.wait_for_index(idx.id, ts, std::time::Duration::from_secs(30)));
                }
            }
        }

        let queries = [
            // Pure JSON facets (no scalar conditions).
            FacetQuery::table("products")
                .select_json(
                    "specs",
                    "processor",
                    vec![Value::text("M4 Pro"), Value::text("M4 Max")],
                )
                .filter_json_range(
                    "specs",
                    "screen_size",
                    DataType::Int64,
                    Bound::Included(Value::Int64(14)),
                    Bound::Included(Value::Int64(16)),
                )
                .count_json("specs", "processor")
                .count_json("specs", "ram")
                .count_json("specs", "touchscreen"),
            // Combined scalar + ordered range + JSON selection + JSON range + scalar & JSON counts.
            FacetQuery::table("products")
                .filter(col("price_cents").ge(lit(100_000_i64)))
                .filter(col("price_cents").le(lit(250_000_i64)))
                .select("category_id", vec![Value::Int64(1)])
                .select(
                    "brand",
                    vec![Value::text("Kinetix"), Value::text("Solstice")],
                )
                .select_json("specs", "processor", vec![Value::text("M4 Pro")])
                .select_json("specs", "touchscreen", vec![Value::Bool(true)])
                .filter_json_range(
                    "specs",
                    "screen_size",
                    DataType::Int64,
                    Bound::Included(Value::Int64(14)),
                    Bound::Unbounded,
                )
                .count("brand")
                .count("in_stock")
                .count_json("specs", "processor")
                .count_json("specs", "ram")
                .count_json("specs", "touchscreen"),
            // FTS over JSON leaf string ("oled") + scalar & JSON disjunctive facets.
            FacetQuery::table("products")
                .matching("idx_fts", "oled")
                .select("in_stock", vec![Value::Bool(true)])
                .select_json(
                    "specs",
                    "ram",
                    vec![Value::text("32 GB"), Value::text("64 GB")],
                )
                .count("brand")
                .count_json("specs", "processor")
                .count_json("specs", "ram"),
        ];

        let ro = engine.begin_read_only();
        for (qi, fq) in queries.iter().enumerate() {
            let (auto_fc, auto_path) = facets(&ro, fq).unwrap();
            assert_eq!(auto_path, FacetPath::Bitmap, "{storage} query {qi}");
            let (ft_fc, _) = facets(&ro, &fq.clone().force(FacetPath::Fetch)).unwrap();
            let (sc_fc, _) = facets(&ro, &fq.clone().force(FacetPath::Scan)).unwrap();

            assert_eq!(auto_fc.matched, sc_fc.matched, "{storage} q{qi} matched");
            assert_eq!(ft_fc.matched, sc_fc.matched, "{storage} q{qi} ft matched");
            assert_eq!(
                auto_fc.columns, sc_fc.columns,
                "{storage} q{qi} scalar cols"
            );
            assert_eq!(ft_fc.columns, sc_fc.columns, "{storage} q{qi} ft cols");
            assert_eq!(
                auto_fc.json_columns, sc_fc.json_columns,
                "{storage} q{qi} json cols"
            );
            assert_eq!(
                ft_fc.json_columns, sc_fc.json_columns,
                "{storage} q{qi} ft json cols"
            );
            if fq.filter.is_none() {
                let (bm_fc, _) = facets(&ro, &fq.clone().force(FacetPath::Bitmap)).unwrap();
                assert_eq!(bm_fc.matched, sc_fc.matched, "{storage} q{qi} bm matched");
                assert_eq!(bm_fc.columns, sc_fc.columns, "{storage} q{qi} bm cols");
                assert_eq!(
                    bm_fc.json_columns, sc_fc.json_columns,
                    "{storage} q{qi} bm json cols"
                );
            }

            // Verify facet_rows total matches `matched` and pages consistently.
            let fr_price = facet_rows(
                &ro,
                fq,
                &["id", "price_cents"],
                &[("price_cents", Order::Asc), ("id", Order::Asc)],
                0,
                10,
            )
            .unwrap();
            assert_eq!(
                fr_price.total, sc_fc.matched,
                "{storage} q{qi} facet_rows total"
            );
            assert_eq!(fr_price.row_ids.len(), sc_fc.matched.min(10));
        }
        drop(ro);

        // Drop JsonBitmap index and verify facet_rows produces exact same rows on Scan.
        let ro_before = engine.begin_read_only();
        let before = facet_rows(
            &ro_before,
            &queries[1],
            &["id", "brand", "price_cents"],
            &[("price_cents", Order::Desc), ("id", Order::Asc)],
            0,
            20,
        )
        .unwrap();
        drop(ro_before);

        execute_sql(&engine, "DROP INDEX idx_specs").unwrap();
        let ro_after = engine.begin_read_only();
        let after = facet_rows(
            &ro_after,
            &queries[1],
            &["id", "brand", "price_cents"],
            &[("price_cents", Order::Desc), ("id", Order::Asc)],
            0,
            20,
        )
        .unwrap();
        assert_eq!(before.total, after.total, "{storage}");
        assert_eq!(before.row_ids, after.row_ids, "{storage}");
        assert_eq!(before.rows.to_rows(), after.rows.to_rows(), "{storage}");
    }
}

#[test]
fn sql_json_bitmap_scan_vs_table_columns_scan() {
    let engine = Engine::create(Arc::new(SimVfs::new(9702)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE gear (id INT PRIMARY KEY, price INT NOT NULL, specs JSON NOT NULL)
         WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_gear_specs ON gear USING BITMAP (specs)",
    )
    .unwrap();

    let mut vals = Vec::new();
    for i in 1..=300_i64 {
        let cpu = if i <= 6 {
            "M4 Ultra"
        } else {
            ["M4 Pro", "Core Ultra 7", "Ryzen 7"][(i as usize) % 3]
        };
        let ram = [16_i64, 32, 64][(i as usize) % 3];
        let touch = i % 2 == 0;
        vals.push(format!(
            r#"({i}, {}, JSON '{{"processor":"{cpu}","ram":{ram},"touch":{touch},"tag":"m{i}"}}')"#,
            1000 + i
        ));
    }
    execute_sql(
        &engine,
        &format!("INSERT INTO gear VALUES {}", vals.join(", ")),
    )
    .unwrap();
    engine.checkpoint().unwrap();

    let ro = engine.begin_read_only();

    // 1. Selective JSON predicate -> planner chooses JsonBitmapScan.
    let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(
        &ro,
        "SELECT id, specs->>'processor', JSON_INT(specs, 'ram')
         FROM gear
         WHERE specs->>'processor' = 'M4 Ultra' AND JSON_BOOL(specs, 'touch') = true
         ORDER BY id ASC",
    )
    .unwrap();
    assert!(
        stats.plan.contains("JsonBitmapScan idx_gear_specs"),
        "expected JsonBitmapScan, got: {}",
        stats.plan
    );
    assert_eq!(
        rs.to_rows(),
        vec![
            vec![Value::Int64(2), Value::text("M4 Ultra"), Value::Int64(64)],
            vec![Value::Int64(4), Value::text("M4 Ultra"), Value::Int64(32)],
            vec![Value::Int64(6), Value::text("M4 Ultra"), Value::Int64(16)],
        ]
    );

    // 2. Wide analytical GROUP BY -> planner stays on TableColumnsScan (shredded subcolumns).
    let (agg_rs, agg_stats) = rizzdb_query::execute_sql_query_with_stats(
        &ro,
        "SELECT specs->>'processor', COUNT(*) FROM gear GROUP BY specs->>'processor' ORDER BY 1 ASC",
    )
    .unwrap();
    assert!(
        agg_stats.plan.contains("TableColumnsScan gear"),
        "expected TableColumnsScan, got: {}",
        agg_stats.plan
    );
    let total: i64 = agg_rs
        .to_rows()
        .iter()
        .map(|r| match r[1] {
            Value::Int64(n) => n,
            _ => 0,
        })
        .sum();
    assert_eq!(total, 300);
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
                    id INT PRIMARY KEY,
                    cat INT NOT NULL,
                    stock INT NOT NULL,
                    score INT NOT NULL,
                    active BOOL NOT NULL,
                    tag TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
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

        let mut rows = Vec::new();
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
            rows.push(format!("({i}, {cat}, {stock}, {score}, {active}, 'w{i}')"));
        }
        for chunk in rows.chunks(500) {
            execute_sql(
                &engine,
                &format!("INSERT INTO widgets VALUES {}", chunk.join(", ")),
            )
            .unwrap();
        }
        engine.checkpoint().unwrap();

        // Wait for async bitmap index before asserting planner choices.
        {
            let ro = engine.begin_read_only();
            let tid = ro.table("widgets").unwrap();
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

        // 3. Sparse filter (`cat = 99` has only 5 rows < LIMIT 10) stays on `BitmapScan`.
        let (sparse_rs, sparse_stats) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, cat FROM widgets WHERE cat = 99 ORDER BY id ASC LIMIT 10",
        )
        .unwrap();
        assert!(
            sparse_stats.plan.contains("BitmapScan idx_widgets_bm"),
            "[{storage}] expected BitmapScan for sparse filter, got: {}",
            sparse_stats.plan
        );
        assert_eq!(sparse_rs.row_count(), 5);

        // 4. Deep pagination past `LIMIT + OFFSET > 1024` (`LIMIT 10 OFFSET 1050` -> limit 1060)
        //    stays on `OrderedIndex` early-stop instead of falling off a cliff to `BitmapScan`.
        let (deep_rs, deep_stats) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, score FROM widgets WHERE cat = 1 AND active = true ORDER BY score DESC, id DESC LIMIT 10 OFFSET 1050",
        )
        .unwrap();
        assert!(
            deep_stats
                .plan
                .contains("OrderedIndex idx_widgets_cat_score"),
            "[{storage}] expected OrderedIndex for deep pagination (>1024), got: {}",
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
                    id INT PRIMARY KEY,
                    cat INT NOT NULL,
                    stock INT NOT NULL,
                    score INT NOT NULL,
                    opt_a INT,
                    opt_b INT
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
        expected_null.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.cmp(&b.2))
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
                    tenant INT NOT NULL,
                    seq INT NOT NULL,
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

#[test]
fn json_and_scalar_bitmap_intersection_and_chunked_limit() {
    for storage in ["column", "row"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(9760 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE catalog_items (
                    id INT PRIMARY KEY,
                    cat INT NOT NULL,
                    brand TEXT NOT NULL,
                    price INT NOT NULL,
                    specs JSON NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ci_cat ON catalog_items USING BITMAP (cat)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ci_brand ON catalog_items USING BITMAP (brand)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_ci_specs ON catalog_items USING BITMAP (specs)",
        )
        .unwrap();

        let n = 1_600i64;
        let brands = ["Alpha", "Beta", "Gamma", "Delta"];
        let rams = ["8 GB", "16 GB", "32 GB", "64 GB"];
        let cpus = ["M3", "M4", "Ryzen 7", "Core 9"];
        let mut vals = Vec::with_capacity(n as usize);
        for i in 1..=n {
            let cat = i % 4;
            let brand = brands[((i / 4) as usize) % brands.len()];
            let ram = rams[((i / 16) as usize) % rams.len()];
            let cpu = cpus[((i / 64) as usize) % cpus.len()];
            let price = 100 + (i * 7) % 900;
            vals.push(format!(
                r#"({i}, {cat}, '{brand}', {price}, JSON '{{"ram":"{ram}","cpu":"{cpu}"}}')"#
            ));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO catalog_items VALUES {}", vals.join(", ")),
        )
        .unwrap();
        engine.checkpoint_flushing().unwrap();

        let ro = engine.begin_read_only();

        // 1. Scalar bitmap (`cat = 1 AND brand = 'Beta'`) intersected with JSON bitmap
        //    (`specs->>'ram' = '64 GB'`) + unordered `LIMIT 10`: must choose `JsonBitmapScan`
        //    over the ~25 intersected candidates (not all 100 scalar matches) and stop after the
        //    first chunk (`<= 32` rows fetched).
        let q_lim = "SELECT id, price FROM catalog_items \
                     WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
                     LIMIT 10";
        let (rs_lim, stats_lim) = rizzdb_query::execute_sql_query_with_stats(&ro, q_lim).unwrap();
        assert!(
            stats_lim.plan.contains("JsonBitmapScan idx_ci_specs"),
            "[{storage}] expected JsonBitmapScan, got: {}",
            stats_lim.plan
        );
        assert_eq!(rs_lim.row_count(), 10);
        // Verify every returned row satisfies all three predicates.
        for row in rs_lim.to_rows() {
            let Value::Int64(id) = row[0] else {
                panic!("expected Int64 id");
            };
            assert_eq!(id % 4, 1);
            assert_eq!(brands[((id / 4) as usize) % brands.len()], "Beta");
            assert_eq!(rams[((id / 16) as usize) % rams.len()], "64 GB");
        }

        // Check LIMIT + OFFSET and LIMIT 0.
        let (rs_off, _) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
             LIMIT 5 OFFSET 5",
        )
        .unwrap();
        assert_eq!(rs_off.row_count(), 5);
        let (rs_zero, _) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
             LIMIT 0",
        )
        .unwrap();
        assert_eq!(rs_zero.row_count(), 0);

        // 2. Disjoint scalar + JSON filters return 0 rows with candidates=0.
        let (rs_empty, stats_empty) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '512 GB' \
             LIMIT 10",
        )
        .unwrap();
        assert_eq!(rs_empty.row_count(), 0);
        assert!(
            stats_empty.plan.contains("candidates=0"),
            "[{storage}] expected candidates=0, got: {}",
            stats_empty.plan
        );

        // 3. Ordered query + GROUP BY over intersected bitmaps match exact expected results.
        let (rs_ord, stats_ord) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT id, price FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
             ORDER BY price DESC, id ASC LIMIT 5",
        )
        .unwrap();
        assert!(
            stats_ord.plan.contains("JsonBitmapScan idx_ci_specs"),
            "[{storage}] expected JsonBitmapScan for ordered query, got: {}",
            stats_ord.plan
        );
        let mut expected_ord: Vec<(i64, i64)> = (1..=n)
            .filter(|&i| {
                i % 4 == 1
                    && brands[((i / 4) as usize) % brands.len()] == "Beta"
                    && rams[((i / 16) as usize) % rams.len()] == "64 GB"
            })
            .map(|i| (i, 100 + (i * 7) % 900))
            .collect();
        expected_ord.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_ord.truncate(5);
        assert_eq!(
            rs_ord.to_rows(),
            expected_ord
                .into_iter()
                .map(|(i, p)| vec![Value::Int64(i), Value::Int64(p)])
                .collect::<Vec<_>>()
        );

        let (rs_grp, _) = rizzdb_query::execute_sql_query_with_stats(
            &ro,
            "SELECT specs->>'cpu' AS cpu, COUNT(*) AS cnt, SUM(price) AS total_p \
             FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
             GROUP BY specs->>'cpu' \
             ORDER BY cpu ASC",
        )
        .unwrap();
        let mut expected_grp: std::collections::BTreeMap<&str, (i64, i64)> =
            std::collections::BTreeMap::new();
        for i in 1..=n {
            if i % 4 == 1
                && brands[((i / 4) as usize) % brands.len()] == "Beta"
                && rams[((i / 16) as usize) % rams.len()] == "64 GB"
            {
                let cpu = cpus[((i / 64) as usize) % cpus.len()];
                let e = expected_grp.entry(cpu).or_insert((0, 0));
                e.0 += 1;
                e.1 += 100 + (i * 7) % 900;
            }
        }
        assert_eq!(
            rs_grp.to_rows(),
            expected_grp
                .into_iter()
                .map(|(cpu, (c, s))| vec![Value::text(cpu), Value::Int64(c), Value::Int64(s)])
                .collect::<Vec<_>>()
        );

        // 4. Uncommitted INSERT + DELETE overlay must be reflected accurately.
        let mut wtx = engine.begin();
        execute_sql_in_txn(
            &mut wtx,
            r#"INSERT INTO catalog_items VALUES (9999, 1, 'Beta', 9999, JSON '{"ram":"64 GB","cpu":"M4"}')"#,
        )
        .unwrap();
        let (ov_rs, _) = rizzdb_query::execute_sql_query_with_stats(
            &wtx,
            "SELECT id, price FROM catalog_items \
             WHERE cat = 1 AND brand = 'Beta' AND specs->>'ram' = '64 GB' \
             ORDER BY price DESC LIMIT 1",
        )
        .unwrap();
        assert_eq!(
            ov_rs.to_rows(),
            vec![vec![Value::Int64(9999), Value::Int64(9999)]]
        );
    }
}

#[test]
fn facet_rows_bitmap_bucket_pruning_pk_walk_and_eq_prefixed_ordered_walk() {
    for storage in ["column", "row"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(9780 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE listings (
                    id INT PRIMARY KEY,
                    cat INT NOT NULL,
                    in_stock BOOL NOT NULL,
                    rating INT NOT NULL,
                    price INT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_listings_facets ON listings USING BITMAP (cat, in_stock, rating)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_listings_cat_price ON listings USING ORDERED (cat, price, id)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "listings");

        let n = 3_000i64;
        let mut vals = Vec::with_capacity(n as usize);
        for i in 1..=n {
            let cat = i % 5;
            let in_stock = i % 10 != 0;
            let rating = 30 + (i % 21); // 30..=50
            let price = 100 + ((i * 37) % 5000);
            vals.push(format!("({i}, {cat}, {in_stock}, {rating}, {price})"));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO listings VALUES {}", vals.join(", ")),
        )
        .unwrap();
        engine.checkpoint_flushing().unwrap();

        let ro = engine.begin_read_only();

        // 1. Multi-column `ORDER BY rating DESC, id ASC LIMIT 5` over dense `in_stock = true`:
        //    prunes to the `rating = 50` bucket and resolves `id ASC` via `key_entries_within`.
        let q1 = rizzdb_query::FacetQuery::table("listings").filter(rizzdb_query::Expr::eq(
            rizzdb_query::Expr::Column("in_stock".to_owned()),
            rizzdb_query::Expr::Literal(Value::Bool(true)),
        ));
        let (res1, prof1) = rizzdb_core::profile::capture(|| {
            rizzdb_query::facet_rows(
                &ro,
                &q1,
                &["id", "rating"],
                &[
                    ("rating", rizzdb_query::Order::Desc),
                    ("id", rizzdb_query::Order::Asc),
                ],
                0,
                5,
            )
            .unwrap()
        });
        let mut expected1: Vec<(i64, i64)> = (1..=n)
            .filter(|&i| i % 10 != 0)
            .map(|i| (i, 30 + (i % 21)))
            .collect();
        expected1.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(res1.total, expected1.len());
        assert_eq!(
            res1.rows.to_rows(),
            expected1[..5]
                .iter()
                .map(|&(id, r)| vec![Value::Int64(id), Value::Int64(r)])
                .collect::<Vec<_>>()
        );
        let fetched1 = prof1.counter(rizzdb_core::profile::Counter::RowsFetched);
        assert!(
            fetched1 <= 200,
            "[{storage}] expected bucket-pruned RowsFetched (<< 2700), got {fetched1}"
        );

        // Dense leading bitmap column (`cat` has 5 buckets of ~540 rows each out of 3,000):
        // `expected = 5 * 3000 / 540 = 27`, `27 * 16 = 432 <= 540`, so `walk_pk_sorted` resolves
        // `id ASC` inside the bucket without reading all 540 rows.
        let (res_dense, prof_dense) = rizzdb_core::profile::capture(|| {
            rizzdb_query::facet_rows(
                &ro,
                &q1,
                &["id", "cat"],
                &[
                    ("cat", rizzdb_query::Order::Desc),
                    ("id", rizzdb_query::Order::Asc),
                ],
                0,
                5,
            )
            .unwrap()
        });
        let mut expected_dense: Vec<(i64, i64)> = (1..=n)
            .filter(|&i| i % 10 != 0)
            .map(|i| (i, i % 5))
            .collect();
        expected_dense.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(
            res_dense.rows.to_rows(),
            expected_dense[..5]
                .iter()
                .map(|&(id, c)| vec![Value::Int64(id), Value::Int64(c)])
                .collect::<Vec<_>>()
        );
        let fetched_dense = prof_dense.counter(rizzdb_core::profile::Counter::RowsFetched);
        assert!(
            fetched_dense <= 16,
            "[{storage}] expected PK walk inside dense bitmap bucket (<= 16 fetched), got {fetched_dense}"
        );

        // 2. Multi-bucket window (`OFFSET` crossing bucket boundary) with `rating DESC, id DESC`.
        let mut expected2 = expected1.clone();
        expected2.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let top_bucket_len = expected2.iter().filter(|&&(_, r)| r == 50).count();
        let off = top_bucket_len.saturating_sub(2);
        let res2 = rizzdb_query::facet_rows(
            &ro,
            &q1,
            &["id", "rating"],
            &[
                ("rating", rizzdb_query::Order::Desc),
                ("id", rizzdb_query::Order::Desc),
            ],
            off,
            6,
        )
        .unwrap();
        assert_eq!(
            res2.rows.to_rows(),
            expected2[off..off + 6]
                .iter()
                .map(|&(id, r)| vec![Value::Int64(id), Value::Int64(r)])
                .collect::<Vec<_>>()
        );

        // 3. Direct primary-key ordering (`ORDER BY id DESC LIMIT 5`) via `walk_pk_sorted`.
        let (res3, prof3) = rizzdb_core::profile::capture(|| {
            rizzdb_query::facet_rows(
                &ro,
                &q1,
                &["id"],
                &[("id", rizzdb_query::Order::Desc)],
                0,
                5,
            )
            .unwrap()
        });
        let mut expected3: Vec<i64> = (1..=n).filter(|&i| i % 10 != 0).collect();
        expected3.reverse();
        assert_eq!(
            res3.rows.to_rows(),
            expected3[..5]
                .iter()
                .map(|&id| vec![Value::Int64(id)])
                .collect::<Vec<_>>()
        );
        let fetched3 = prof3.counter(rizzdb_core::profile::Counter::RowsFetched);
        assert!(
            fetched3 <= 16,
            "[{storage}] expected bounded RowsFetched for direct PK walk, got {fetched3}"
        );

        // 4. Equality-prefixed ordered walk: `cat = 1 AND in_stock = true ORDER BY price ASC, id ASC LIMIT 5`
        //    walks `idx_listings_cat_price (cat, price, id)` inside `cat = 1`.
        let q4 = rizzdb_query::FacetQuery::table("listings").filter(rizzdb_query::Expr::and(
            rizzdb_query::Expr::eq(
                rizzdb_query::Expr::Column("cat".to_owned()),
                rizzdb_query::Expr::Literal(Value::Int64(1)),
            ),
            rizzdb_query::Expr::eq(
                rizzdb_query::Expr::Column("in_stock".to_owned()),
                rizzdb_query::Expr::Literal(Value::Bool(true)),
            ),
        ));
        let (res4, prof4) = rizzdb_core::profile::capture(|| {
            rizzdb_query::facet_rows(
                &ro,
                &q4,
                &["id", "price"],
                &[
                    ("price", rizzdb_query::Order::Asc),
                    ("id", rizzdb_query::Order::Asc),
                ],
                0,
                5,
            )
            .unwrap()
        });
        let mut expected4: Vec<(i64, i64)> = (1..=n)
            .filter(|&i| i % 5 == 1 && i % 10 != 0)
            .map(|i| (i, 100 + ((i * 37) % 5000)))
            .collect();
        expected4.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(
            res4.rows.to_rows(),
            expected4[..5]
                .iter()
                .map(|&(id, p)| vec![Value::Int64(id), Value::Int64(p)])
                .collect::<Vec<_>>()
        );
        let fetched4 = prof4.counter(rizzdb_core::profile::Counter::RowsFetched);
        assert!(
            fetched4 <= 16,
            "[{storage}] expected bounded RowsFetched for eq-prefixed ordered walk, got {fetched4}"
        );

        // 5. Uncommitted transaction overlay falls back cleanly and returns exact results.
        let mut wtx = engine.begin();
        execute_sql_in_txn(&mut wtx, "INSERT INTO listings VALUES (0, 1, true, 50, 1)").unwrap();
        let res5 = rizzdb_query::facet_rows(
            &wtx,
            &q1,
            &["id", "rating"],
            &[
                ("rating", rizzdb_query::Order::Desc),
                ("id", rizzdb_query::Order::Asc),
            ],
            0,
            2,
        )
        .unwrap();
        assert_eq!(
            res5.rows.to_rows()[0],
            vec![Value::Int64(0), Value::Int64(50)]
        );
    }
}

#[test]
fn limit_pk_lookup_join_and_key_lookup_evaluate_residual_filters() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(7178));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
        for ddl in [
            format!(
                "CREATE TABLE accounts (id INT PRIMARY KEY, handle TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE profiles (user_id INT PRIMARY KEY, status TEXT NOT NULL, tier TEXT NOT NULL, pad TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE regions (id INT PRIMARY KEY, active BOOL NOT NULL, code TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE events (id INT PRIMARY KEY, account_id INT NOT NULL, region_id INT NOT NULL) WITH (storage = '{storage}')"
            ),
        ] {
            assert_eq!(execute_sql(&engine, &ddl).unwrap(), SqlResult::Ddl);
        }

        // 8,000 profiles with 200-byte padding (~2 MiB raw) so materializing `profiles` in a
        // hash join exceeds the 512 KiB QueryMemoryPool tested below.
        let pad = "p".repeat(200);
        for chunk in 0..8 {
            let mut accs = Vec::with_capacity(1_000);
            let mut profs = Vec::with_capacity(1_000);
            for i in 0..1_000 {
                let id = chunk * 1_000 + i + 1;
                accs.push(format!("({id}, 'user-{id:04}')"));
                let status = if id % 10 == 0 { "paused" } else { "active" };
                let tier = if id > 5_000 && id % 20 == 0 {
                    "late_vip"
                } else if id % 25 == 0 {
                    "vip"
                } else {
                    "std"
                };
                profs.push(format!("({id}, '{status}', '{tier}', '{pad}')"));
            }
            execute_sql(
                &engine,
                &format!("INSERT INTO accounts VALUES {}", accs.join(", ")),
            )
            .unwrap();
            execute_sql(
                &engine,
                &format!("INSERT INTO profiles VALUES {}", profs.join(", ")),
            )
            .unwrap();
        }
        execute_sql(
            &engine,
            "INSERT INTO regions VALUES (1, true, 'EU'), (2, false, 'OLD'), (3, true, 'US')",
        )
        .unwrap();
        let evs: Vec<String> = (1..=1_000)
            .map(|e| format!("({e}, {}, {})", e * 7, e % 3 + 1))
            .collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO events VALUES {}", evs.join(", ")),
        )
        .unwrap();

        let pool = rizzdb_query::QueryMemoryPool::new(512 * 1024);

        // 1. Dense lookup filter with filter-only column (status is NOT selected) + ORDER BY +
        //    LIMIT + OFFSET inside a tight 512 KiB pool.
        let dense = pool
            .run(|| {
                let SqlResult::Query(rs) = execute_sql(
                    &engine,
                    "SELECT a.id, a.handle, p.tier \
                     FROM accounts a \
                     JOIN profiles p ON p.user_id = a.id \
                     WHERE p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 10 OFFSET 5",
                )?
                else {
                    panic!("expected query");
                };
                Ok(rs.to_rows())
            })
            .unwrap();
        let expected_dense: Vec<Vec<Value>> = (1..=50_i64)
            .filter(|id| id % 10 != 0)
            .skip(5)
            .take(10)
            .map(|id| {
                let tier = if id % 25 == 0 { "vip" } else { "std" };
                vec![
                    Value::Int64(id),
                    Value::text(&format!("user-{id:04}")),
                    Value::text(tier),
                ]
            })
            .collect();
        assert_eq!(dense, expected_dense, "[{storage}] dense lookup filter");

        // 2. Sparse lookup filter requiring window widening (`tier = 'vip'` matches 1 in 25),
        //    still bounded within 512 KiB.
        let sparse = pool
            .run(|| {
                let SqlResult::Query(rs) = execute_sql(
                    &engine,
                    "SELECT a.id, p.status \
                     FROM accounts a \
                     JOIN profiles p ON p.user_id = a.id \
                     WHERE p.tier = 'vip' AND p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 12",
                )?
                else {
                    panic!("expected query");
                };
                Ok(rs.to_rows())
            })
            .unwrap();
        let expected_sparse: Vec<Vec<Value>> = (1..=5_000_i64)
            .filter(|id| id % 25 == 0 && id % 10 != 0)
            .take(12)
            .map(|id| vec![Value::Int64(id), Value::text("active")])
            .collect();
        assert_eq!(
            sparse, expected_sparse,
            "[{storage}] sparse window widening"
        );

        // 3. Very sparse filter whose first match is past TOP_K_MAX_LIMIT (`id > 5000`):
        //    falls back cleanly to hash join and returns exact rows.
        let SqlResult::Query(fallback_rs) = execute_sql(
            &engine,
            "SELECT a.id, p.tier \
             FROM accounts a \
             JOIN profiles p ON p.user_id = a.id \
             WHERE p.tier = 'late_vip' \
             ORDER BY a.id ASC LIMIT 5",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let expected_fallback: Vec<Vec<Value>> = (5_001..=8_000_i64)
            .filter(|id| id % 20 == 0)
            .take(5)
            .map(|id| vec![Value::Int64(id), Value::text("late_vip")])
            .collect();
        assert_eq!(
            fallback_rs.to_rows(),
            expected_fallback,
            "[{storage}] fallback past TOP_K_MAX_LIMIT"
        );

        // 4. LEFT JOIN with ON-clause filter on lookup table keeps driving rows with NULLs
        //    when the lookup filter fails, while WHERE on right table filters out NULLs.
        let left_on = pool
            .run(|| {
                let SqlResult::Query(rs) = execute_sql(
                    &engine,
                    "SELECT a.id, p.status \
                     FROM accounts a \
                     LEFT JOIN profiles p ON p.user_id = a.id AND p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 12",
                )?
                else {
                    panic!("expected query");
                };
                Ok(rs.to_rows())
            })
            .unwrap();
        let expected_left_on: Vec<Vec<Value>> = (1..=12_i64)
            .map(|id| {
                vec![
                    Value::Int64(id),
                    if id % 10 == 0 {
                        Value::Null
                    } else {
                        Value::text("active")
                    },
                ]
            })
            .collect();
        assert_eq!(left_on, expected_left_on, "[{storage}] LEFT JOIN ON filter");

        let SqlResult::Query(left_where_rs) = execute_sql(
            &engine,
            "SELECT a.id, p.status \
             FROM accounts a \
             LEFT JOIN profiles p ON p.user_id = a.id \
             WHERE p.status = 'active' \
             ORDER BY a.id ASC LIMIT 12",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let expected_left_where: Vec<Vec<Value>> = (1..=20_i64)
            .filter(|id| id % 10 != 0)
            .take(12)
            .map(|id| vec![Value::Int64(id), Value::text("active")])
            .collect();
        assert_eq!(
            left_where_rs.to_rows(),
            expected_left_where,
            "[{storage}] LEFT JOIN WHERE filter"
        );

        // A left-only ON predicate on LEFT JOIN must NOT be pushed into the left scan: rows
        // failing `a.id > 5` still appear with NULL right columns.
        let SqlResult::Query(left_on_left_rs) = execute_sql(
            &engine,
            "SELECT a.id, p.status \
             FROM accounts a \
             LEFT JOIN profiles p ON p.user_id = a.id AND a.id > 5 AND p.status = 'active' \
             ORDER BY a.id ASC LIMIT 8",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let expected_left_on_left: Vec<Vec<Value>> = (1..=8_i64)
            .map(|id| {
                vec![
                    Value::Int64(id),
                    if id > 5 {
                        Value::text("active")
                    } else {
                        Value::Null
                    },
                ]
            })
            .collect();
        assert_eq!(
            left_on_left_rs.to_rows(),
            expected_left_on_left,
            "[{storage}] LEFT JOIN left-only ON predicate preserved"
        );

        // 5. Chained 3-way PK lookup join with residual filters on both lookup tables.
        let chained = pool
            .run(|| {
                let SqlResult::Query(rs) = execute_sql(
                    &engine,
                    "SELECT e.id, p.tier, r.code \
                     FROM events e \
                     JOIN profiles p ON p.user_id = e.account_id \
                     JOIN regions r ON r.id = e.region_id \
                     WHERE p.status = 'active' AND r.active = true \
                     ORDER BY e.id DESC LIMIT 8",
                )?
                else {
                    panic!("expected query");
                };
                Ok(rs.to_rows())
            })
            .unwrap();
        let expected_chained: Vec<Vec<Value>> = (1..=1_000_i64)
            .rev()
            .filter(|&e| {
                let aid = e * 7;
                let rid = e % 3 + 1;
                aid % 10 != 0 && rid != 2
            })
            .take(8)
            .map(|e| {
                let aid = e * 7;
                let rid = e % 3 + 1;
                let tier = if aid > 5_000 && aid % 20 == 0 {
                    "late_vip"
                } else if aid % 25 == 0 {
                    "vip"
                } else {
                    "std"
                };
                let code = if rid == 1 { "EU" } else { "US" };
                vec![Value::Int64(e), Value::text(tier), Value::text(code)]
            })
            .collect();
        assert_eq!(
            chained, expected_chained,
            "[{storage}] chained lookup filters"
        );

        // 6. Small-side CTE joined to a large filtered PK lookup table (`lookup_by_keys`)
        //    succeeds inside the 512 KiB budget without materializing all 8,000 profiles.
        let cte_lookup = pool
            .run(|| {
                let SqlResult::Query(rs) = execute_sql(
                    &engine,
                    "WITH top_ev AS ( \
                         SELECT account_id, COUNT(*) AS cnt \
                         FROM events WHERE id <= 20 GROUP BY account_id \
                     ) \
                     SELECT t.account_id, p.tier \
                     FROM top_ev t \
                     JOIN profiles p ON p.user_id = t.account_id \
                     WHERE p.status = 'active' \
                     ORDER BY t.account_id ASC",
                )?
                else {
                    panic!("expected query");
                };
                Ok(rs.to_rows())
            })
            .unwrap();
        let expected_cte: Vec<Vec<Value>> = (1..=20_i64)
            .map(|e| e * 7)
            .filter(|aid| aid % 10 != 0)
            .map(|aid| {
                let tier = if aid % 25 == 0 { "vip" } else { "std" };
                vec![Value::Int64(aid), Value::text(tier)]
            })
            .collect();
        assert_eq!(
            cte_lookup, expected_cte,
            "[{storage}] small-side lookup_by_keys filter"
        );

        // 7. Uncommitted transaction overlay (INSERT/UPDATE/DELETE on filtered lookup table).
        let mut wtx = engine.begin();
        execute_sql_in_txn(
            &mut wtx,
            "UPDATE profiles SET status = 'paused' WHERE user_id = 1",
        )
        .unwrap();
        execute_sql_in_txn(&mut wtx, "DELETE FROM profiles WHERE user_id = 2").unwrap();
        execute_sql_in_txn(&mut wtx, "INSERT INTO accounts VALUES (0, 'user-0000')").unwrap();
        execute_sql_in_txn(
            &mut wtx,
            "INSERT INTO profiles VALUES (0, 'active', 'vip', 'new')",
        )
        .unwrap();
        let SqlResult::Query(overlay_rs) = execute_sql_in_txn(
            &mut wtx,
            "SELECT a.id, p.tier \
             FROM accounts a \
             JOIN profiles p ON p.user_id = a.id \
             WHERE p.status = 'active' \
             ORDER BY a.id ASC LIMIT 3",
        )
        .unwrap() else {
            panic!("expected query");
        };
        assert_eq!(
            overlay_rs.to_rows(),
            vec![
                vec![Value::Int64(0), Value::text("vip")],
                vec![Value::Int64(3), Value::text("std")],
                vec![Value::Int64(4), Value::text("std")],
            ],
            "[{storage}] uncommitted overlay"
        );
    }
}

#[test]
fn row_point_and_row_points_report_rows_fetched() {
    let engine = Engine::create(Arc::new(SimVfs::new(1810)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, label TEXT NOT NULL) WITH (storage = 'column')",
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
            id INT PRIMARY KEY,
            cat INT NOT NULL,
            in_stock BOOL NOT NULL,
            rating INT NOT NULL,
            score INT NOT NULL,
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
        let mut tx = engine.begin();
        for id in 1..=2_000_i64 {
            let cat = (id % 2) + 1; // 1,000 rows per category
            let in_stock = id % 10 != 0; // 90% in stock
            let rating = ((id / 2) % 50) + 1;
            let score = (id * 7) % 100;
            execute_sql_in_txn(
                &mut tx,
                &format!(
                    "INSERT INTO catalog VALUES ({id}, {cat}, {in_stock}, {rating}, {score}, '{pad}-{id}')"
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();
    let ro = engine.begin_read_only();
    let tid = ro.table("catalog").unwrap();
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
    // Reading 12 rows of 3 small columns (`id`, `rating`, `in_stock`) without `big_pad` (260 B/row)
    // and without scanning 384 rows' `in_stock` chunks stays tiny in file_read_bytes.
    assert!(
        prof.counter(Counter::FileReadBytes) < 64 * 1024,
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

#[test]
fn vectorized_expr_case_dict_and_derived_flattening() {
    let engine = Engine::create(Arc::new(SimVfs::new(7920)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ev ( \
             id INT PRIMARY KEY, \
             sess TEXT, \
             ev_type TEXT, \
             status TEXT, \
             ts INT NOT NULL, \
             amt INT, \
             denom INT \
         ) WITH (storage = 'column')",
    )
    .unwrap();

    // Seed enough rows across multiple batches & checkpoint so column chunks use Dict encoding
    // for low-cardinality `ev_type` and `status`, plus NULLs in `ev_type`/`status`/`amt`/`denom`.
    let mut wtx = engine.begin();
    let rows = [
        (
            1,
            Some("s1"),
            Some("page_view"),
            Some("paid"),
            1050,
            Some(100),
            Some(2),
        ),
        (
            2,
            Some("s1"),
            Some("search"),
            Some("paid"),
            1080,
            Some(200),
            Some(4),
        ),
        (
            3,
            Some("s1"),
            Some("purchase"),
            Some("cancelled"),
            1120,
            Some(500),
            Some(0),
        ),
        (
            4,
            Some("s2"),
            Some("product_view"),
            Some("delivered"),
            1150,
            Some(300),
            Some(3),
        ),
        (
            5,
            Some("s2"),
            Some("add_to_cart"),
            Some("paid"),
            1210,
            Some(400),
            Some(0),
        ),
        (6, Some("s3"), None, None, 1250, None, Some(0)),
        (
            7,
            Some("order_9"),
            Some("purchase"),
            Some("paid"),
            1260,
            Some(999),
            Some(1),
        ),
    ];
    for (id, sess, ev_type, status, ts, amt, denom) in rows {
        let fmt_opt_str = |o: Option<&str>| match o {
            Some(s) => format!("'{s}'"),
            None => "NULL".to_owned(),
        };
        let fmt_opt_i = |o: Option<i64>| match o {
            Some(v) => v.to_string(),
            None => "NULL".to_owned(),
        };
        execute_sql_in_txn(
            &mut wtx,
            &format!(
                "INSERT INTO ev VALUES ({id}, {}, {}, {}, {ts}, {}, {})",
                fmt_opt_str(sess),
                fmt_opt_str(ev_type),
                fmt_opt_str(status),
                fmt_opt_i(amt),
                fmt_opt_i(denom),
            ),
        )
        .unwrap();
    }
    wtx.commit().unwrap();
    engine.checkpoint().unwrap();

    // 1. Derived table under GROUP BY + conditional SUM(CASE ...) must flatten directly onto `ev`
    //    (no materialized virtual table `o` in EXPLAIN ANALYZE) and return exact bucket sums.
    let ord_q = "SELECT bkt, \
                        COUNT(*) AS total_cnt, \
                        SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END) AS cancelled_cnt, \
                        SUM(CASE WHEN status != 'cancelled' THEN amt ELSE 0 END) AS rev_cents \
                 FROM ( \
                     SELECT (ts - 1000) / 100 AS bkt, status, amt \
                     FROM ev \
                     WHERE ts >= 1000 AND ts < 1300 \
                 ) o \
                 GROUP BY bkt \
                 ORDER BY bkt ASC";
    assert_eq!(
        query_rows(&engine, ord_q),
        vec![
            vec![
                Value::Int64(0),
                Value::Int64(2),
                Value::Int64(0),
                Value::Int64(300)
            ],
            vec![
                Value::Int64(1),
                Value::Int64(2),
                Value::Int64(1),
                Value::Int64(300)
            ],
            // Row 6 has status = NULL -> `status != 'cancelled'` is NULL (not true) -> ELSE 0.
            vec![
                Value::Int64(2),
                Value::Int64(3),
                Value::Int64(0),
                Value::Int64(1399)
            ],
        ]
    );
    let SqlResult::Explain(ea) = execute_sql(&engine, &format!("EXPLAIN ANALYZE {ord_q}")).unwrap()
    else {
        panic!("expected Explain");
    };
    assert!(
        ea.contains("TableColumnsScan ev"),
        "derived table should flatten onto base table `ev`: {ea}"
    );
    assert!(
        !ea.contains("TableColumnsScan o"),
        "derived table `o` must not be materialized: {ea}"
    );

    // 2. Simple CASE over Dict column (`CaseTextToIntLut`) + searched CASE with IN list + NOT LIKE.
    let funnel_q = "SELECT max_stage, COUNT(*) AS sessions, SUM(e0) AS e0, SUM(e1) AS e1, SUM(e4) AS e4 \
                    FROM ( \
                        SELECT sess, \
                               MAX(CASE ev_type \
                                   WHEN 'page_view' THEN 0 \
                                   WHEN 'search' THEN 1 \
                                   WHEN 'product_view' THEN 2 \
                                   WHEN 'add_to_cart' THEN 3 \
                                   WHEN 'purchase' THEN 4 \
                                   ELSE -1 END) AS max_stage, \
                               SUM(CASE WHEN ev_type = 'page_view' THEN 1 ELSE 0 END) AS e0, \
                               SUM(CASE WHEN ev_type IN ('search', 'filter_apply') THEN 1 ELSE 0 END) AS e1, \
                               SUM(CASE WHEN ev_type = 'purchase' THEN 1 ELSE 0 END) AS e4 \
                        FROM ev \
                        WHERE sess != '' AND sess NOT LIKE 'order_%' \
                        GROUP BY sess \
                    ) s \
                    WHERE max_stage >= 0 \
                    GROUP BY max_stage \
                    ORDER BY max_stage ASC";
    assert_eq!(
        query_rows(&engine, funnel_q),
        vec![
            vec![
                Value::Int64(3),
                Value::Int64(1),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0)
            ],
            vec![
                Value::Int64(4),
                Value::Int64(1),
                Value::Int64(1),
                Value::Int64(1),
                Value::Int64(1)
            ],
        ]
    );

    // 3. Searched CASE short-circuits fallible THEN branch (`amt / denom` must not divide by zero
    //    on rows where `denom = 0`).
    let sc_q = "SELECT id, CASE WHEN denom != 0 THEN amt / denom ELSE -1 END AS ratio \
                FROM ev ORDER BY id ASC";
    assert_eq!(
        query_rows(&engine, sc_q),
        vec![
            vec![Value::Int64(1), Value::Int64(50)],
            vec![Value::Int64(2), Value::Int64(50)],
            vec![Value::Int64(3), Value::Int64(-1)],
            vec![Value::Int64(4), Value::Int64(100)],
            vec![Value::Int64(5), Value::Int64(-1)],
            vec![Value::Int64(6), Value::Int64(-1)],
            vec![Value::Int64(7), Value::Int64(999)],
        ]
    );

    // 4. All-NULL dictionary column in `=`, `IN`, `LIKE`, and simple `CASE` must not panic.
    execute_sql(
        &engine,
        "CREATE TABLE all_nulls (id INT PRIMARY KEY, tag TEXT) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO all_nulls VALUES (1, NULL), (2, NULL)").unwrap();
    engine.checkpoint().unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*), \
                    SUM(CASE WHEN tag = 'x' THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN tag IN ('x', 'y') THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN tag LIKE 'x%' THEN 1 ELSE 0 END), \
                    MAX(CASE tag WHEN 'x' THEN 1 ELSE -1 END) \
             FROM all_nulls"
        ),
        vec![vec![
            Value::Int64(2),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(-1),
        ]]
    );

    // 5. Checked division-by-zero and integer overflow in vectorized scan expressions fail cleanly.
    let div_err = execute_sql(&engine, "SELECT amt / denom FROM ev WHERE id = 3").unwrap_err();
    assert!(matches!(div_err, Error::InvalidQuery { .. }), "{div_err:?}");

    // 6. Single-use CTE flattening under GROUP BY + HAVING + ORDER BY + LIMIT.
    let cte_q = "WITH base AS (SELECT (ts - 1000) / 100 AS bkt, amt FROM ev WHERE amt IS NOT NULL) \
                 SELECT bkt, SUM(amt) AS total FROM base GROUP BY bkt HAVING SUM(amt) >= 600 ORDER BY total DESC LIMIT 1";
    assert_eq!(
        query_rows(&engine, cte_q),
        vec![vec![Value::Int64(2), Value::Int64(1399)]]
    );
}

#[test]
fn high_cardinality_text_and_wide_int_group_by_with_nulls_and_repeats() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE agg_src ( \
            id INT PRIMARY KEY, \
            sess TEXT, \
            uid INT, \
            tag TEXT NOT NULL, \
            val INT NOT NULL \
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
