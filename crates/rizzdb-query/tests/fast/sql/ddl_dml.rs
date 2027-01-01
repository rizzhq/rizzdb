use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    Order, Query, SqlResult, col, count_star, execute_sql, execute_sql_in_txn, execute_sql_query,
    lit, parse, prepare_sql, sum,
};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

#[test]
fn ddl_dml_transactions_and_typed_literals() {
    let vfs = Arc::new(SimVfs::new(3401));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    assert_eq!(
        execute_sql(
            &engine,
            "CREATE TABLE items (
                id BIGINT PRIMARY KEY,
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
    // `EXPLAIN LOGICAL` prints the plan `EXPLAIN` does.
    assert!(log.contains("Filter (NOT (id < 2))"), "{log}");
}

#[test]
fn plain_explain_handles_scalar_where_json_bitmap_and_expr_group_by() {
    let vfs = Arc::new(SimVfs::new(3402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, title TEXT, attrs JSON)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_attrs ON items USING BITMAP (attrs)",
    )
    .unwrap();
    let mut values = Vec::with_capacity(100);
    for i in 0..100 {
        let color = if i == 0 { "red" } else { "blue" };
        let brand = if i % 2 == 0 { "acme" } else { "globex" };
        values.push(format!(
            "({i}, 'Item{i}', '{{\"color\":\"{color}\",\"brand\":\"{brand}\"}}')"
        ));
    }
    execute_sql(
        &engine,
        &format!("INSERT INTO items VALUES {}", values.join(", ")),
    )
    .unwrap();

    for sql in [
        "SELECT count(*) FROM items WHERE attrs->>'color' = 'red'",
        "SELECT count(*) FROM items WHERE lower(title) = 'alpha'",
        "SELECT attrs->>'brand' AS b, count(*) FROM items GROUP BY attrs->>'brand'",
    ] {
        let SqlResult::Explain(plain) = execute_sql(&engine, &format!("EXPLAIN {sql}")).unwrap()
        else {
            panic!("expected plain EXPLAIN for {sql}");
        };
        let SqlResult::Explain(analyzed) =
            execute_sql(&engine, &format!("EXPLAIN ANALYZE {sql}")).unwrap()
        else {
            panic!("expected EXPLAIN ANALYZE for {sql}");
        };
        let plain_lines: Vec<&str> = plain.lines().collect();
        let analyzed_lines: Vec<&str> = analyzed.lines().take(plain_lines.len()).collect();
        assert_eq!(
            plain_lines, analyzed_lines,
            "plain EXPLAIN differed from EXPLAIN ANALYZE prefix for {sql}"
        );
    }

    let SqlResult::Explain(json_plan) = execute_sql(
        &engine,
        "EXPLAIN SELECT count(*) FROM items WHERE attrs->>'color' = 'red'",
    )
    .unwrap() else {
        panic!("expected Explain");
    };
    assert!(
        json_plan.contains("JsonBitmapScan idx_items_attrs"),
        "expected JsonBitmapScan in plain EXPLAIN: {json_plan}"
    );
}

#[test]
fn explain_aggregate_over_join_labels_columns_from_joined_inputs() {
    let vfs = Arc::new(SimVfs::new(34021));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT, qty BIGINT, price BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 10, 2, 100), (2, 20, 1, 250)",
    )
    .unwrap();
    let SqlResult::Explain(plan) = execute_sql(
        &engine,
        "EXPLAIN SELECT a.cat, sum(b.price) FROM items a JOIN items b ON b.id = a.qty GROUP BY a.cat",
    )
    .unwrap() else {
        panic!("expected Explain");
    };
    assert!(
        plan.contains("HashAggregate group=[cat] aggs=[SUM(price)]"),
        "expected group=[cat] aggs=[SUM(price)] in EXPLAIN:\n{plan}"
    );
}

#[test]
fn sql_matches_reference_model_and_enforces_safety_guards() {
    let vfs = Arc::new(SimVfs::new(3403));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, grp TEXT, v BIGINT, f DOUBLE)",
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
    let tid = ro.table(&rizzdb_core::ObjectName::in_public("t")).unwrap();
    let def = ro.table_def(tid).unwrap();
    let snap = ro.scan(tid).unwrap();

    let sql_rs = execute_sql_query(
        &ro,
        "SELECT grp, COUNT(*) AS \"count(*)\", SUM(v) AS \"sum(v)\" FROM t WHERE v >= -5 OR grp IS NULL GROUP BY grp ORDER BY grp ASC",
    )
    .unwrap();
    let prog = Query::table("t")
        .filter(col("v").ge(lit(-5)).or(col("grp").is_null()))
        .group_by(["grp"])
        .agg(count_star())
        .agg(sum("v"))
        .order_by("grp", Order::AscNullsLast);
    let expected = rizzdb_model::query::evaluate(&prog.bind(&def).unwrap(), snap).unwrap();
    rizzdb_model::query::matches(&expected, &sql_rs).unwrap();

    // Recursion depth cap (> 64 nested parentheses is refused cleanly, no stack overflow).
    let deep = format!(
        "SELECT id FROM t WHERE {}id = 1{}",
        "(".repeat(80),
        ")".repeat(80)
    );
    let err = parse(&deep).unwrap_err();
    assert!(
        matches!(err, Error::InvalidQuery { ref message, .. } if message.contains("maximum depth")),
        "unexpected error: {err:?}"
    );

    // Untyped string literals coerce to the other operand's type (`'1'` -> `1`, `'x'` -> 22P02),
    // while typed TEXT values (`::text` or a TEXT column) stay strictly typed; numeric comparison
    // Int64 <-> Float64 coerces losslessly.
    let err = execute_sql(&engine, "SELECT id FROM t WHERE id = '1'::text").unwrap_err();
    assert!(matches!(err, Error::InvalidQuery { .. }), "{err:?}");
    let err = execute_sql(&engine, "SELECT id FROM t WHERE id = 'x'").unwrap_err();
    assert!(matches!(err, Error::InvalidValue { .. }), "{err:?}");
    assert_eq!(
        query_rows(&engine, "SELECT id FROM t WHERE id = '1'"),
        vec![vec![Value::Int64(1)]]
    );
    let coerced = execute_sql(&engine, "SELECT id FROM t WHERE id = 1.0").unwrap();
    let SqlResult::Query(rs) = coerced else {
        panic!("expected query result");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1)]]);

    // Ambiguous unqualified column in self-join is refused.
    let err = execute_sql(&engine, "SELECT id FROM t a INNER JOIN t b ON a.id = b.id").unwrap_err();
    assert!(
        matches!(err, Error::InvalidQuery { ref message, .. } if message.contains("ambiguous")),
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
            id BIGINT PRIMARY KEY,
            balance BIGINT,
            bonus BIGINT,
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

    // Division by zero and integer overflow fail cleanly with typed SQLSTATE errors.
    let err = execute_sql(
        &engine,
        "UPDATE accounts SET balance = balance / 0 WHERE id = 1",
    )
    .unwrap_err();
    assert!(matches!(err, Error::DivisionByZero), "{err:?}");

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
    assert!(matches!(err, Error::NumericOverflow), "{err:?}");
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
        "CREATE TABLE r (id BIGINT PRIMARY KEY, a BIGINT, s TEXT, m7 BIGINT, m10 BIGINT, m50 BIGINT, m33 BIGINT)",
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
    execute_sql(
        &engine,
        "ALTER TABLE r ADD COLUMN c BIGINT NOT NULL DEFAULT 7",
    )
    .unwrap();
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

#[test]
fn phase45_ddl_drop_alter_truncate() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4501));
    let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, qty BIGINT)",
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
            "ALTER TABLE items ADD COLUMN price BIGINT NOT NULL DEFAULT 5"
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
    execute_sql(&engine, "CREATE TABLE items (k BIGINT PRIMARY KEY, v TEXT)").unwrap();
    execute_sql(&engine, "INSERT INTO items VALUES (42, 'reborn')").unwrap();
    engine.close().unwrap();

    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert_eq!(
        query_rows(&reopened, "SELECT k, v FROM items"),
        vec![vec![Value::Int64(42), Value::text("reborn")]]
    );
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
                    id BIGINT PRIMARY KEY,
                    brand TEXT NOT NULL,
                    price BIGINT NOT NULL
                ) WITH (storage = 'column')"
            )
            .unwrap(),
            SqlResult::Ddl
        );
        assert_eq!(
            execute_sql(
                &engine,
                "CREATE TABLE orders (
                    id BIGINT PRIMARY KEY,
                    product_id BIGINT NOT NULL,
                    qty BIGINT NOT NULL
                ) WITH (storage = 'row')"
            )
            .unwrap(),
            SqlResult::Ddl
        );

        // Verify catalog recorded distinct per-table storage backends.
        {
            let r = engine.begin();
            let prod_def = r
                .table_def(
                    r.table(&rizzdb_core::ObjectName::in_public("products"))
                        .unwrap(),
                )
                .unwrap();
            let ord_def = r
                .table_def(
                    r.table(&rizzdb_core::ObjectName::in_public("orders"))
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(prod_def.storage, rizzdb_core::TableStorage::Column);
            assert_eq!(ord_def.storage, rizzdb_core::TableStorage::Lsm);
        }

        // Invalid options / values are rejected.
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad1 (id BIGINT PRIMARY KEY) WITH (storage = 'parquet')"
            ),
            Err(Error::InvalidQuery { .. })
        ));
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad2 (id BIGINT PRIMARY KEY) WITH (compression = 'zstd')"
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
                r.table_def(
                    r.table(&rizzdb_core::ObjectName::in_public("products"))
                        .unwrap()
                )
                .unwrap()
                .storage,
                rizzdb_core::TableStorage::Column
            );
            assert_eq!(
                r.table_def(
                    r.table(&rizzdb_core::ObjectName::in_public("orders"))
                        .unwrap()
                )
                .unwrap()
                .storage,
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

/// docs/internals/indexes-and-segments.md: `BANDS (...)` on a bitmap index's column creates a banded position with those
/// bounds (one column alone, or among others); bounds that are not ascending values of the
/// column's type, and `BANDS` on an ordered index, are refused.
#[test]
fn create_index_with_bands() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4502));
    let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, price BIGINT NOT NULL, \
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
    let t = tx
        .table(&rizzdb_core::ObjectName::in_public("items"))
        .unwrap();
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
                "CREATE TABLE w (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, a BIGINT, s TEXT NOT NULL) \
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
        insert(&mut tx, &mut model, 0..600);
        tx.commit().unwrap();
        engine.checkpoint().unwrap();
        let mut tx = engine.begin();
        insert(&mut tx, &mut model, 600..700);
        tx.commit().unwrap();

        let mut tx = engine.begin();
        // Own rows beside the committed ones.
        insert(&mut tx, &mut model, 700..750);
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
        let n = affected(&mut tx, "DELETE FROM w WHERE id IN (3, 601, 725, 99999)");
        assert_eq!(n, 3, "{storage}");
        for id in [3, 601, 725] {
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

#[test]
fn predicate_update_and_delete_across_row_and_column_storage_with_indexes_and_overlay() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(1250));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, grp BIGINT NOT NULL, code BIGINT NOT NULL, qty BIGINT NOT NULL, note TEXT) WITH (storage = '{storage}')"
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
        "CREATE TABLE IF NOT EXISTS items (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, code BIGINT NOT NULL, body TEXT NOT NULL)",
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
        "CREATE TABLE IF NOT EXISTS items (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, code BIGINT NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    let SqlResult::Query(rs) = execute_sql(&engine, "SELECT COUNT(*) FROM items").unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1)]]);

    // Plain CREATE TABLE still errors with TableExists.
    let err = execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, x BIGINT NOT NULL)",
    );
    assert!(matches!(err, Err(Error::TableExists { .. })), "{err:?}");

    // Ordered, unique, bitmap, and fulltext CREATE INDEX IF NOT EXISTS are all idempotent.
    for ddl in [
        "CREATE INDEX IF NOT EXISTS idx_cat ON items (cat)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_code ON items (code)",
        "CREATE INDEX IF NOT EXISTS idx_cat_bm ON items USING BITMAP (cat)",
        "CREATE INDEX IF NOT EXISTS idx_body_ft ON items USING FULLTEXT (body)",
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
fn exact_decimal_literals_preserve_18_digits_without_f64_rounding() {
    let engine = Engine::create(Arc::new(SimVfs::new(3501)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount DECIMAL(18, 4) NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO ledger VALUES (1, 12345678901234.5678), (2, -12345678901234.5678)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE ledger ADD COLUMN fee DECIMAL(18, 4) NOT NULL DEFAULT 98765432109876.5432",
    )
    .unwrap();
    execute_sql(
        &engine,
        "UPDATE ledger SET amount = 12345678901234.5679 WHERE id = 1",
    )
    .unwrap();

    let dec = |unscaled: i128| Value::Decimal(rizzdb_core::Decimal::new(unscaled, 4).unwrap());
    let SqlResult::Query(rs) =
        execute_sql(&engine, "SELECT id, amount, fee FROM ledger ORDER BY id").unwrap()
    else {
        panic!("expected query");
    };
    let rows = rs.to_rows();
    assert_eq!(rows[0][1], dec(123_456_789_012_345_679));
    assert_eq!(rows[0][2], dec(987_654_321_098_765_432));
    assert_eq!(rows[1][1], dec(-123_456_789_012_345_678));

    // CAST and ::DECIMAL also preserve exact base-10 precision.
    let SqlResult::Query(rs2) = execute_sql(
        &engine,
        "SELECT CAST(12345678901234.5678 AS DECIMAL(18, 4)), (-12345678901234.5678)::DECIMAL(18, 4)",
    )
    .unwrap() else {
        panic!("expected query");
    };
    let r2 = rs2.to_rows();
    assert_eq!(r2[0][0], dec(123_456_789_012_345_678));
    assert_eq!(r2[0][1], dec(-123_456_789_012_345_678));
}

#[test]
fn explicit_txn_statement_failure_rolls_back_partial_writes_only() {
    let engine = Engine::create(Arc::new(SimVfs::new(3502)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY, code BIGINT NOT NULL, bal BIGINT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE UNIQUE INDEX idx_code ON accounts (code)").unwrap();
    wait_ordered_indexes_ready(&engine, "accounts");
    execute_sql(&engine, "INSERT INTO accounts VALUES (1, 100, 50)").unwrap();

    // Multi-row INSERT failing on row 3 must roll back rows 1-2 while keeping earlier txn writes.
    let mut tx = engine.begin();
    execute_sql_in_txn(&mut tx, "INSERT INTO accounts VALUES (2, 200, 60)").unwrap();
    let err = execute_sql_in_txn(
        &mut tx,
        "INSERT INTO accounts VALUES (10, 1000, 1), (11, 1100, 2), (1, 9999, 3)",
    );
    assert!(matches!(err, Err(Error::DuplicateKey { .. })), "{err:?}");

    // Multi-row UPDATE failing midway (division by zero on row 2) must roll back row 1's update.
    let err_upd = execute_sql_in_txn(&mut tx, "UPDATE accounts SET bal = 100 / (id - 2)");
    assert!(err_upd.is_err(), "expected div-by-zero error");

    tx.commit().unwrap();

    let SqlResult::Query(rs) =
        execute_sql(&engine, "SELECT id, code, bal FROM accounts ORDER BY id").unwrap()
    else {
        panic!("expected query");
    };
    assert_eq!(
        rs.to_rows(),
        vec![
            vec![Value::Int64(1), Value::Int64(100), Value::Int64(50)],
            vec![Value::Int64(2), Value::Int64(200), Value::Int64(60)],
        ]
    );
}

#[test]
fn sql_validation_rejects_non_finite_floats_duplicate_columns_multiple_pks_and_non_bool_where() {
    let engine = Engine::create(Arc::new(SimVfs::new(3503)), EngineConfig::default()).unwrap();

    // Case-insensitive duplicate column names in CREATE TABLE.
    assert!(
        execute_sql(
            &engine,
            "CREATE TABLE bad_dup (id BIGINT PRIMARY KEY, a BIGINT, A INT)"
        )
        .is_err()
    );
    // Multiple PRIMARY KEY constraints in CREATE TABLE.
    assert!(
        execute_sql(
            &engine,
            "CREATE TABLE bad_pk1 (a BIGINT PRIMARY KEY, b BIGINT PRIMARY KEY)"
        )
        .is_err()
    );
    assert!(
        execute_sql(
            &engine,
            "CREATE TABLE bad_pk2 (a BIGINT PRIMARY KEY, b BIGINT, PRIMARY KEY (a, b))"
        )
        .is_err()
    );

    execute_sql(
        &engine,
        "CREATE TABLE nums (id BIGINT PRIMARY KEY, x BIGINT NOT NULL, f FLOAT)",
    )
    .unwrap();
    // Case-insensitive duplicate column in ALTER TABLE ADD / RENAME.
    assert!(execute_sql(&engine, "ALTER TABLE nums ADD COLUMN X INT").is_err());
    assert!(execute_sql(&engine, "ALTER TABLE nums RENAME COLUMN f TO X").is_err());

    // Duplicate target columns in INSERT and UPDATE.
    assert!(execute_sql(&engine, "INSERT INTO nums (id, ID, x) VALUES (1, 1, 2)").is_err());
    execute_sql(&engine, "INSERT INTO nums VALUES (1, 10, 1.5)").unwrap();
    assert!(execute_sql(&engine, "UPDATE nums SET x = 1, X = 2 WHERE id = 1").is_err());

    // Non-finite float literals and arithmetic are rejected consistently.
    assert!(execute_sql(&engine, "SELECT 1e400").is_err());
    assert!(execute_sql(&engine, "SELECT 1e308 * 10.0").is_err());
    assert!(execute_sql(&engine, "INSERT INTO nums VALUES (2, 1, 1e400)").is_err());
    assert!(execute_sql(&engine, "UPDATE nums SET f = 1e308 * 10.0 WHERE id = 1").is_err());

    // Non-boolean WHERE, HAVING, and searched CASE WHEN are rejected instead of silently false.
    assert!(execute_sql(&engine, "SELECT 1 WHERE 1").is_err());
    assert!(execute_sql(&engine, "SELECT id + 1 FROM nums WHERE 1").is_err());
    assert!(execute_sql(&engine, "SELECT id FROM nums WHERE x").is_err());
    assert!(
        execute_sql(
            &engine,
            "SELECT id, COUNT(*) FROM nums GROUP BY id HAVING 1"
        )
        .is_err()
    );
    assert!(execute_sql(&engine, "SELECT CASE WHEN 1 THEN 'a' ELSE 'b' END").is_err());
}

#[test]
fn dml_insert_select_values_and_update_expressions() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9201));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE src (id BIGINT PRIMARY KEY, name TEXT NOT NULL, qty BIGINT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE dst (
            id BIGINT PRIMARY KEY,
            label TEXT NOT NULL DEFAULT 'unset',
            total BIGINT NOT NULL DEFAULT 0,
            price DECIMAL(10, 2) NOT NULL DEFAULT 1.50
        )",
    )
    .unwrap();

    // VALUES with arbitrary expressions, functions, CASE, CAST, parameters, and DEFAULT.
    let ins_prep = rizzdb_query::prepare_sql(
        "INSERT INTO src VALUES (1, LOWER('ALICE'), 2 + 3), (2, COALESCE($1, 'bob'), ABS(-7))",
    )
    .unwrap();
    assert_eq!(ins_prep.param_count(), 1);
    assert_eq!(
        ins_prep.execute(&engine, &[Value::Null]).unwrap(),
        SqlResult::Affected(2)
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, name, qty FROM src ORDER BY id ASC"),
        vec![
            vec![Value::Int64(1), Value::text("alice"), Value::Int64(5)],
            vec![Value::Int64(2), Value::text("bob"), Value::Int64(7)],
        ]
    );

    // INSERT INTO ... SELECT ... with column list, expressions, WHERE, and omitted DEFAULT cols.
    let ins_sel = rizzdb_query::prepare_sql(
        "INSERT INTO dst (id, label, total) SELECT id, UPPER(name), qty * $1 FROM src WHERE qty >= $2",
    )
    .unwrap();
    assert_eq!(ins_sel.param_count(), 2);
    let desc = ins_sel.describe(&engine.begin_read_only()).unwrap();
    assert_eq!(desc.param_types.len(), 2);
    assert!(desc.columns.is_none());
    assert_eq!(
        ins_sel
            .execute(&engine, &[Value::Int64(10), Value::Int64(5)])
            .unwrap(),
        SqlResult::Affected(2)
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, label, total, CAST(price AS TEXT) FROM dst ORDER BY id ASC"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::text("ALICE"),
                Value::Int64(50),
                Value::text("1.50"),
            ],
            vec![
                Value::Int64(2),
                Value::text("BOB"),
                Value::Int64(70),
                Value::text("1.50"),
            ],
        ]
    );

    // Self-insert (`INSERT INTO dst SELECT ... FROM dst`) materializes source first without looping.
    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO dst (id, label, total) SELECT id + 10, label || '_copy', total + 1 FROM dst"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, label, total FROM dst ORDER BY id ASC"),
        vec![
            vec![Value::Int64(1), Value::text("ALICE"), Value::Int64(50)],
            vec![Value::Int64(2), Value::text("BOB"), Value::Int64(70)],
            vec![
                Value::Int64(11),
                Value::text("ALICE_copy"),
                Value::Int64(51)
            ],
            vec![Value::Int64(12), Value::text("BOB_copy"), Value::Int64(71)],
        ]
    );

    // INSERT ... VALUES with explicit DEFAULT keyword.
    execute_sql(
        &engine,
        "INSERT INTO dst VALUES (20, DEFAULT, DEFAULT, DEFAULT)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT label, total, CAST(price AS TEXT) FROM dst WHERE id = 20"
        ),
        vec![vec![
            Value::text("unset"),
            Value::Int64(0),
            Value::text("1.50")
        ]]
    );

    // UPDATE SET with arbitrary scalar expressions, CASE, functions, and SET col = DEFAULT.
    execute_sql(
        &engine,
        "UPDATE dst SET label = CASE WHEN total > 60 THEN LOWER(label) ELSE label || '!' END, total = DEFAULT WHERE id IN (1, 2)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, label, total FROM dst WHERE id IN (1, 2) ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1), Value::text("ALICE!"), Value::Int64(0)],
            vec![Value::Int64(2), Value::text("bob"), Value::Int64(0)],
        ]
    );

    // Column count mismatch in INSERT ... SELECT is rejected.
    assert!(execute_sql(&engine, "INSERT INTO dst (id, label) SELECT id FROM src").is_err());
}

#[test]
fn ddl_defaults_and_check_constraints_persist_and_enforce() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9202));
    {
        let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE accounts (
                id BIGINT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT 'anon',
                balance BIGINT NOT NULL DEFAULT 100 CHECK (balance >= 0),
                tier BIGINT CHECK (tier IS NULL OR tier >= 1),
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                CONSTRAINT chk_name_nonempty CHECK (LENGTH(name) > 0)
            )",
        )
        .unwrap();

        // Invalid DEFAULT / CHECK rejected at CREATE TABLE time.
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad_def (id BIGINT PRIMARY KEY, x BIGINT DEFAULT 'not_int')"
            )
            .is_err()
        );
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad_chk (id BIGINT PRIMARY KEY, CHECK (no_such_col > 0))"
            )
            .is_err()
        );

        // Omitted columns evaluate defaults; NULL passes CHECK under 3VL.
        execute_sql(&engine, "INSERT INTO accounts (id) VALUES (1)").unwrap();
        let rows = query_rows(
            &engine,
            "SELECT id, name, balance, tier, created_at IS NOT NULL FROM accounts WHERE id = 1",
        );
        assert_eq!(
            rows,
            vec![vec![
                Value::Int64(1),
                Value::text("anon"),
                Value::Int64(100),
                Value::Null,
                Value::Bool(true),
            ]]
        );

        // CHECK violation returns Error::CheckViolation and rolls back multi-row INSERT atomically.
        let err = execute_sql(
            &engine,
            "INSERT INTO accounts (id, name, balance) VALUES (2, 'ok', 10), (3, 'neg', -5)",
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::CheckViolation(_)),
            "expected CheckViolation, got {err:?}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM accounts"),
            vec![vec![Value::Int64(1)]]
        );

        // Named CHECK constraint violation reports constraint name.
        let err = execute_sql(
            &engine,
            "INSERT INTO accounts (id, name, balance) VALUES (4, '', 50)",
        )
        .unwrap_err();
        assert!(
            matches!(
                &err,
                rizzdb_core::Error::CheckViolation(v) if v.constraint == "chk_name_nonempty"
            ),
            "expected chk_name_nonempty CheckViolation, got {err:?}"
        );

        // Checkpoint and close so we verify catalog v3 persistence across reopen.
        engine.checkpoint_flushing().unwrap();
    }

    // Reopen from VFS: DEFAULT expressions and CHECK constraints must still apply!
    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    execute_sql(&reopened, "INSERT INTO accounts (id) VALUES (2)").unwrap();
    assert_eq!(
        query_rows(
            &reopened,
            "SELECT id, name, balance FROM accounts ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1), Value::text("anon"), Value::Int64(100)],
            vec![Value::Int64(2), Value::text("anon"), Value::Int64(100)],
        ]
    );

    // CHECK enforced on UPDATE (non-PK batch path) with atomic rollback on partial failure.
    let err = execute_sql(&reopened, "UPDATE accounts SET balance = balance - 150").unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::CheckViolation(_)));
    assert_eq!(
        query_rows(&reopened, "SELECT balance FROM accounts ORDER BY id ASC"),
        vec![vec![Value::Int64(100)], vec![Value::Int64(100)]]
    );

    // CHECK enforced on PK-change UPDATE path.
    let err = execute_sql(
        &reopened,
        "UPDATE accounts SET id = 99, balance = -1 WHERE id = 2",
    )
    .unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::CheckViolation(_)));
    assert_eq!(
        query_rows(
            &reopened,
            "SELECT id, balance FROM accounts ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Int64(100)],
        ]
    );

    // ALTER TABLE DROP COLUMN rejects dropping a column referenced by a CHECK constraint.
    assert!(execute_sql(&reopened, "ALTER TABLE accounts DROP COLUMN balance").is_err());
}

#[test]
fn dml_insert_on_conflict_upsert_and_unique_constraints() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9301));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE users (
            id BIGINT PRIMARY KEY,
            email TEXT UNIQUE,
            name TEXT NOT NULL DEFAULT 'anon',
            hits BIGINT NOT NULL DEFAULT 1 CHECK (hits >= 0)
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE pairs (
            id BIGINT PRIMARY KEY,
            a BIGINT NOT NULL,
            b BIGINT NOT NULL,
            label TEXT NOT NULL,
            UNIQUE (a, b)
        )",
    )
    .unwrap();
    wait_ordered_indexes_ready(&engine, "users");
    wait_ordered_indexes_ready(&engine, "pairs");

    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO users (id, email, name, hits) VALUES (1, 'a@x.io', 'Alice', 10), (2, 'b@x.io', 'Bob', 20)"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );

    // ON CONFLICT DO NOTHING (no target): skips PK conflict and email unique-index conflict.
    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO users (id, email, name, hits) VALUES
                (1, 'new1@x.io', 'DupPk', 1),
                (3, 'b@x.io', 'DupEmail', 1),
                (4, 'd@x.io', 'Dan', 5)
             ON CONFLICT DO NOTHING"
        )
        .unwrap(),
        SqlResult::Affected(1)
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, email, name, hits FROM users ORDER BY id"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::text("a@x.io"),
                Value::text("Alice"),
                Value::Int64(10),
            ],
            vec![
                Value::Int64(2),
                Value::text("b@x.io"),
                Value::text("Bob"),
                Value::Int64(20),
            ],
            vec![
                Value::Int64(4),
                Value::text("d@x.io"),
                Value::text("Dan"),
                Value::Int64(5),
            ],
        ]
    );

    // ON CONFLICT (id) DO NOTHING catches PK conflict, NOT a conflict on separate unique `email`.
    assert!(
        execute_sql(
            &engine,
            "INSERT INTO users (id, email, name) VALUES (5, 'a@x.io', 'ConflictEmail') ON CONFLICT (id) DO NOTHING"
        )
        .is_err()
    );

    // NULL in UNIQUE column never conflicts.
    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO users (id, email, name) VALUES (5, NULL, 'N1'), (6, NULL, 'N2') ON CONFLICT (email) DO NOTHING"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );

    // ON CONFLICT (email) DO UPDATE SET with EXCLUDED, existing row reference, and WHERE filter.
    let upsert = rizzdb_query::prepare_sql(
        "INSERT INTO users (id, email, name, hits) VALUES ($1, $2, $3, $4)
         ON CONFLICT (email) DO UPDATE
           SET name = EXCLUDED.name, hits = users.hits + EXCLUDED.hits
           WHERE users.hits < $5",
    )
    .unwrap();
    assert_eq!(upsert.param_count(), 5);
    let desc = upsert.describe(&engine.begin_read_only()).unwrap();
    assert_eq!(desc.param_types.len(), 5);
    assert_eq!(desc.param_types[4], Some(rizzdb_core::DataType::Int64));
    assert!(desc.columns.is_none());

    // Conflicts on a@x.io (hits 10 < 15 -> updates to Alice2, 13).
    assert_eq!(
        upsert
            .execute(
                &engine,
                &[
                    Value::Int64(99),
                    Value::text("a@x.io"),
                    Value::text("Alice2"),
                    Value::Int64(3),
                    Value::Int64(15),
                ]
            )
            .unwrap(),
        SqlResult::Affected(1)
    );
    // Conflicts on b@x.io (hits 20 < 15 is false -> skipped, Affected(0)).
    assert_eq!(
        upsert
            .execute(
                &engine,
                &[
                    Value::Int64(100),
                    Value::text("b@x.io"),
                    Value::text("Bob2"),
                    Value::Int64(5),
                    Value::Int64(15),
                ]
            )
            .unwrap(),
        SqlResult::Affected(0)
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, name, hits FROM users WHERE id IN (1, 2) ORDER BY id"
        ),
        vec![
            vec![Value::Int64(1), Value::text("Alice2"), Value::Int64(13)],
            vec![Value::Int64(2), Value::text("Bob"), Value::Int64(20)],
        ]
    );

    // CHECK violation during DO UPDATE rolls back the whole multi-row statement atomically.
    let err = execute_sql(
        &engine,
        "INSERT INTO users (id, email, name, hits) VALUES (7, 'g@x.io', 'Grace', 5), (1, 'a@x.io', 'Neg', 1)
         ON CONFLICT (id) DO UPDATE SET hits = -1",
    )
    .unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::CheckViolation(_)));
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM users WHERE id = 7"),
        vec![vec![Value::Int64(0)]]
    );

    // Composite UNIQUE target in any column order + INSERT ... SELECT ... ON CONFLICT.
    execute_sql(
        &engine,
        "INSERT INTO pairs VALUES (1, 10, 20, 'v1'), (2, 10, 30, 'v2')",
    )
    .unwrap();
    assert_eq!(
        execute_sql(
            &engine,
            "INSERT INTO pairs SELECT id + 10, a, b, label || '_new' FROM pairs
             ON CONFLICT (b, a) DO UPDATE SET label = EXCLUDED.label"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, a, b, label FROM pairs ORDER BY id"),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(10),
                Value::Int64(20),
                Value::text("v1_new"),
            ],
            vec![
                Value::Int64(2),
                Value::Int64(10),
                Value::Int64(30),
                Value::text("v2_new"),
            ],
        ]
    );

    // Missing unique arbiter is rejected.
    let err = execute_sql(
        &engine,
        "INSERT INTO users (id, email, name) VALUES (8, 'h@x.io', 'H') ON CONFLICT (name) DO NOTHING",
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("there is no unique or exclusion constraint"),
        "unexpected error: {err}"
    );
}

#[test]
fn dml_returning_on_insert_update_delete() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9302));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE items (
            id BIGINT PRIMARY KEY,
            name TEXT NOT NULL DEFAULT 'unnamed',
            qty BIGINT NOT NULL DEFAULT 1
        )",
    )
    .unwrap();

    // INSERT ... VALUES ... RETURNING expressions, aliases, DEFAULTs, and params.
    let ins = rizzdb_query::prepare_sql(
        "INSERT INTO items (id, name, qty) VALUES (1, 'apple', 3), (2, DEFAULT, DEFAULT)
         RETURNING id, UPPER(name) AS uname, qty + $1 AS adj",
    )
    .unwrap();
    let desc = ins.describe(&engine.begin_read_only()).unwrap();
    assert_eq!(
        desc.columns,
        Some(vec![
            ("id".to_owned(), rizzdb_core::DataType::Int64),
            ("uname".to_owned(), rizzdb_core::DataType::Text),
            ("adj".to_owned(), rizzdb_core::DataType::Int64),
        ])
    );
    let SqlResult::Query(rs) = ins.execute(&engine, &[Value::Int64(10)]).unwrap() else {
        panic!("expected SqlResult::Query for INSERT RETURNING");
    };
    assert_eq!(rs.columns(), desc.columns.unwrap().as_slice());
    assert_eq!(
        rs.to_rows(),
        vec![
            vec![Value::Int64(1), Value::text("APPLE"), Value::Int64(13)],
            vec![Value::Int64(2), Value::text("UNNAMED"), Value::Int64(11)],
        ]
    );

    // INSERT ... ON CONFLICT DO NOTHING RETURNING * emits only inserted rows (0 rows keeps schema).
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 'dup', 9), (3, 'pear', 4) ON CONFLICT (id) DO NOTHING RETURNING *",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(
        rs.to_rows(),
        vec![vec![Value::Int64(3), Value::text("pear"), Value::Int64(4)]]
    );
    let SqlResult::Query(empty_rs) = execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 'dup', 9) ON CONFLICT (id) DO NOTHING RETURNING id, name",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(empty_rs.row_count(), 0);
    assert_eq!(empty_rs.columns().len(), 2);

    // INSERT ... ON CONFLICT DO UPDATE RETURNING emits inserted + updated rows (skips WHERE-filtered).
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "INSERT INTO items VALUES (1, 'apple', 5), (2, 'skip', 5), (4, 'plum', 2)
         ON CONFLICT (id) DO UPDATE SET qty = items.qty + EXCLUDED.qty WHERE items.qty > 1
         RETURNING id, qty",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(
        rs.to_rows(),
        vec![
            vec![Value::Int64(1), Value::Int64(8)],
            vec![Value::Int64(4), Value::Int64(2)],
        ]
    );

    // UPDATE ... RETURNING (non-PK batch path and PK-change path).
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "UPDATE items SET qty = qty * 2 WHERE id IN (1, 3) RETURNING id, qty",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    let mut rows = rs.to_rows();
    rows.sort_by_key(|r| match r[0] {
        Value::Int64(n) => n,
        _ => 0,
    });
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(16)],
            vec![Value::Int64(3), Value::Int64(8)],
        ]
    );
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "UPDATE items SET name = 'plum_moved' WHERE id = 4 RETURNING id, name",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(
        rs.to_rows(),
        vec![vec![Value::Int64(4), Value::text("plum_moved")]]
    );

    // DELETE ... RETURNING returns pre-delete rows; 0-match preserves columns.
    let SqlResult::Query(rs) = execute_sql(
        &engine,
        "DELETE FROM items WHERE id = 4 RETURNING id, name, qty",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(
        rs.to_rows(),
        vec![vec![
            Value::Int64(4),
            Value::text("plum_moved"),
            Value::Int64(2)
        ]]
    );
    let SqlResult::Query(empty_del) = execute_sql(
        &engine,
        "DELETE FROM items WHERE id = 999 RETURNING id, name",
    )
    .unwrap() else {
        panic!("expected Query");
    };
    assert_eq!(empty_del.row_count(), 0);
    assert_eq!(empty_del.columns().len(), 2);

    // Aggregates are rejected in RETURNING.
    assert!(execute_sql(&engine, "DELETE FROM items WHERE id = 2 RETURNING COUNT(*)").is_err());
}

#[test]
fn dml_foreign_keys_enforcement_and_persistence() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9401));
    {
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        // DDL validation errors: missing parent, non-unique parent column, type mismatch, arity.
        execute_sql(
            &engine,
            "CREATE TABLE orgs (id BIGINT PRIMARY KEY, code TEXT UNIQUE, title TEXT)",
        )
        .unwrap();
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad1 (id BIGINT PRIMARY KEY, o BIGINT REFERENCES nonexistent(id))"
            )
            .is_err()
        );
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad2 (id BIGINT PRIMARY KEY, t TEXT REFERENCES orgs(title))"
            )
            .is_err()
        );
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad3 (id BIGINT PRIMARY KEY, o TEXT REFERENCES orgs(id))"
            )
            .is_err()
        );
        assert!(
            execute_sql(
                &engine,
                "CREATE TABLE bad4 (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT, FOREIGN KEY (a, b) REFERENCES orgs(id))"
            )
            .is_err()
        );

        // Single-column FK (RESTRICT/NO ACTION, CASCADE, SET NULL on DELETE and UPDATE via UNIQUE).
        execute_sql(
            &engine,
            "CREATE TABLE teams (
                id BIGINT PRIMARY KEY,
                org_id BIGINT REFERENCES orgs(id) ON DELETE RESTRICT,
                org_code TEXT REFERENCES orgs(code) ON UPDATE CASCADE ON DELETE SET NULL
            )",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE members (
                id BIGINT PRIMARY KEY,
                team_id BIGINT REFERENCES teams(id) ON DELETE CASCADE
            )",
        )
        .unwrap();
        // Composite FK with explicit constraint name and MATCH SIMPLE NULL semantics.
        execute_sql(
            &engine,
            "CREATE TABLE region_codes (
                country TEXT NOT NULL,
                code BIGINT NOT NULL,
                label TEXT,
                PRIMARY KEY (country, code)
            )",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE addresses (
                id BIGINT PRIMARY KEY,
                country TEXT,
                code BIGINT,
                CONSTRAINT fk_addr_region FOREIGN KEY (country, code)
                    REFERENCES region_codes (country, code) ON DELETE RESTRICT
            )",
        )
        .unwrap();
        // Self-referencing FK with CASCADE.
        execute_sql(
            &engine,
            "CREATE TABLE nodes (
                id BIGINT PRIMARY KEY,
                parent_id BIGINT REFERENCES nodes(id) ON DELETE CASCADE
            )",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "orgs");

        execute_sql(
            &engine,
            "INSERT INTO orgs VALUES (1, 'acme', 'Acme'), (2, 'beta', 'Beta')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO teams VALUES (10, 1, 'acme'), (20, 2, 'beta'), (30, NULL, NULL)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO members VALUES (100, 10), (101, 10)").unwrap();

        // Child INSERT violation returns ForeignKeyViolation and rolls back multi-row INSERT.
        let err = execute_sql(
            &engine,
            "INSERT INTO teams VALUES (40, 1, 'acme'), (41, 999, 'acme')",
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::ForeignKeyViolation(_)),
            "expected ForeignKeyViolation, got {err:?}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM teams"),
            vec![vec![Value::Int64(3)]]
        );

        // ON CONFLICT DO UPDATE violating child FK rolls back atomically.
        let err = execute_sql(
            &engine,
            "INSERT INTO teams VALUES (10, 999, 'acme')
             ON CONFLICT (id) DO UPDATE SET org_id = EXCLUDED.org_id",
        )
        .unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::ForeignKeyViolation(_)));
        assert_eq!(
            query_rows(&engine, "SELECT org_id FROM teams WHERE id = 10"),
            vec![vec![Value::Int64(1)]]
        );

        // Parent UPDATE on UNIQUE `code` triggers ON UPDATE CASCADE into `teams.org_code`.
        execute_sql(&engine, "UPDATE orgs SET code = 'acme2' WHERE id = 1").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, org_code FROM teams WHERE id = 10"),
            vec![vec![Value::Int64(10), Value::text("acme2")]]
        );

        // Parent ON CONFLICT DO UPDATE on UNIQUE `code` also triggers ON UPDATE CASCADE.
        execute_sql(
            &engine,
            "INSERT INTO orgs VALUES (1, 'acme3', 'Acme')
             ON CONFLICT (id) DO UPDATE SET code = EXCLUDED.code",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, org_code FROM teams WHERE id = 10"),
            vec![vec![Value::Int64(10), Value::text("acme3")]]
        );

        // Parent DELETE with RESTRICT fails with RestrictViolation (SQLSTATE 23001) and preserves parent row.
        let err = execute_sql(&engine, "DELETE FROM orgs WHERE id = 1").unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::RestrictViolation(_)));
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM orgs"),
            vec![vec![Value::Int64(2)]]
        );

        // Deleting team 10 cascades to members 100 and 101.
        execute_sql(&engine, "DELETE FROM teams WHERE id = 10").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM members"),
            vec![vec![Value::Int64(0)]]
        );
        // Now org 1 has no referencing teams and can be deleted.
        execute_sql(&engine, "DELETE FROM orgs WHERE id = 1").unwrap();

        // Clear org_id on team 20 (leaving org_code = 'beta'), then DELETE org 2 -> SET NULL on org_code.
        execute_sql(&engine, "UPDATE teams SET org_id = NULL WHERE id = 20").unwrap();
        execute_sql(&engine, "DELETE FROM orgs WHERE id = 2").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT org_id, org_code FROM teams WHERE id = 20"),
            vec![vec![Value::Null, Value::Null]]
        );

        // Composite FK + MATCH SIMPLE (partial NULL passes, non-null invalid fails with named constraint).
        execute_sql(
            &engine,
            "INSERT INTO region_codes VALUES ('US', 1, 'East'), ('CZ', 2, 'Prague')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO addresses VALUES (1, 'US', 1), (2, 'NOPE', NULL), (3, NULL, 999)",
        )
        .unwrap();
        let err = execute_sql(&engine, "INSERT INTO addresses VALUES (4, 'US', 99)").unwrap_err();
        assert!(
            matches!(
                &err,
                rizzdb_core::Error::ForeignKeyViolation(v) if v.constraint == "fk_addr_region"
            ),
            "expected named fk_addr_region violation, got {err:?}"
        );

        // Self-referencing FK: out-of-order multi-row INSERT, self-cycle (10, 10), and recursive CASCADE delete.
        execute_sql(
            &engine,
            "INSERT INTO nodes VALUES (2, 1), (3, 2), (1, NULL), (10, 10)",
        )
        .unwrap();
        execute_sql(&engine, "DELETE FROM nodes WHERE id = 1").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, parent_id FROM nodes ORDER BY id"),
            vec![vec![Value::Int64(10), Value::Int64(10)]]
        );
        // Deleting self-referencing cycle row succeeds.
        execute_sql(&engine, "DELETE FROM nodes WHERE id = 10").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM nodes"),
            vec![vec![Value::Int64(0)]]
        );

        // SET NULL into a NOT NULL or CHECK-violating column aborts parent delete atomically.
        execute_sql(&engine, "CREATE TABLE p_nn (id BIGINT PRIMARY KEY)").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE c_nn (id BIGINT PRIMARY KEY, pid BIGINT NOT NULL REFERENCES p_nn(id) ON DELETE SET NULL)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO p_nn VALUES (1)").unwrap();
        execute_sql(&engine, "INSERT INTO c_nn VALUES (10, 1)").unwrap();
        assert!(execute_sql(&engine, "DELETE FROM p_nn WHERE id = 1").is_err());
        assert_eq!(
            query_rows(&engine, "SELECT id FROM p_nn"),
            vec![vec![Value::Int64(1)]]
        );

        // DDL dependency guards: DROP TABLE, TRUNCATE, DROP COLUMN, DROP INDEX on referenced target fail.
        assert!(matches!(
            execute_sql(&engine, "DROP TABLE orgs"),
            Err(rizzdb_core::Error::ForeignKeyViolation(_))
        ));
        assert!(matches!(
            execute_sql(&engine, "TRUNCATE orgs"),
            Err(rizzdb_core::Error::Unsupported { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "ALTER TABLE orgs DROP COLUMN code"),
            Err(rizzdb_core::Error::ForeignKeyViolation(_))
        ));
        assert!(matches!(
            execute_sql(&engine, "ALTER TABLE teams DROP COLUMN org_id"),
            Err(rizzdb_core::Error::ForeignKeyViolation(_))
        ));
        // Self-referencing table CAN be truncated and dropped.
        execute_sql(&engine, "TRUNCATE nodes").unwrap();
        execute_sql(&engine, "DROP TABLE nodes").unwrap();

        // Explicit transaction rollback on single-row FK violation leaves earlier txn writes intact.
        {
            let mut tx = engine.begin();
            execute_sql_in_txn(&mut tx, "INSERT INTO orgs VALUES (5, 'five', 'Five')").unwrap();
            let err = execute_sql_in_txn(&mut tx, "INSERT INTO teams VALUES (50, 9999, 'five')")
                .unwrap_err();
            assert!(matches!(err, rizzdb_core::Error::ForeignKeyViolation(_)));
            // Valid insert referencing uncommitted parent row in the same txn succeeds!
            execute_sql_in_txn(&mut tx, "INSERT INTO teams VALUES (51, 5, 'five')").unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(
            query_rows(&engine, "SELECT id FROM teams WHERE id >= 50 ORDER BY id"),
            vec![vec![Value::Int64(51)]]
        );

        engine.checkpoint_flushing().unwrap();
    }

    // Reopen from VFS: catalog v4 FK definitions must persist and continue enforcing!
    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert!(matches!(
        execute_sql(&reopened, "INSERT INTO teams VALUES (99, 8888, NULL)"),
        Err(rizzdb_core::Error::ForeignKeyViolation(_))
    ));
    assert!(matches!(
        execute_sql(&reopened, "DELETE FROM orgs WHERE id = 5"),
        Err(rizzdb_core::Error::RestrictViolation(_))
    ));
    execute_sql(&reopened, "UPDATE orgs SET code = 'five_new' WHERE id = 5").unwrap();
    assert_eq!(
        query_rows(&reopened, "SELECT org_code FROM teams WHERE id = 51"),
        vec![vec![Value::text("five_new")]]
    );
}

#[test]
fn dml_foreign_keys_differential_vs_sqlite() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(9402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    let stmts: &[&str] = &[
        "CREATE TABLE p (id BIGINT PRIMARY KEY, code TEXT UNIQUE)",
        "CREATE TABLE c_restrict (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p(id) ON DELETE RESTRICT)",
        "CREATE TABLE c_cascade (id BIGINT PRIMARY KEY, pcode TEXT REFERENCES p(code) ON UPDATE CASCADE ON DELETE CASCADE)",
        "CREATE TABLE c_setnull (id BIGINT PRIMARY KEY, pcode TEXT REFERENCES p(code) ON UPDATE SET NULL ON DELETE SET NULL)",
        "CREATE TABLE gc (id BIGINT PRIMARY KEY, cid BIGINT REFERENCES c_cascade(id) ON DELETE CASCADE)",
        "CREATE TABLE tree (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES tree(id) ON DELETE CASCADE)",
        "INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "INSERT INTO c_restrict VALUES (1, 1), (2, NULL)",
        "INSERT INTO c_restrict VALUES (3, 99)", // error
        "INSERT INTO c_cascade VALUES (10, 'a'), (20, 'b')",
        "INSERT INTO c_cascade VALUES (30, 'missing')", // error
        "INSERT INTO c_setnull VALUES (100, 'a'), (200, 'b'), (300, NULL)",
        "INSERT INTO gc VALUES (1000, 10), (2000, 20)",
        "INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 2), (4, 1)",
        "INSERT INTO tree VALUES (5, 999)", // error
        // DELETE p(1) blocked by c_restrict
        "DELETE FROM p WHERE id = 1",
        // UPDATE p(2).code -> 'b2': cascades to c_cascade(20), sets NULL in c_setnull(200)
        "UPDATE p SET code = 'b2' WHERE id = 2",
        // DELETE p(2): cascades to c_cascade(20) -> gc(2000); c_setnull(200) already NULL
        "DELETE FROM p WHERE id = 2",
        // Clear c_restrict(1) -> DELETE p(1): cascades to c_cascade(10) -> gc(1000), sets NULL in c_setnull(100)
        "UPDATE c_restrict SET pid = NULL WHERE id = 1",
        "DELETE FROM p WHERE id = 1",
        // Self-referencing tree cascade delete
        "DELETE FROM tree WHERE id = 2",
        // Invalid child UPDATE rejected
        "UPDATE c_restrict SET pid = 42 WHERE id = 2",
    ];

    let mut rizz_outcomes = Vec::with_capacity(stmts.len());
    for &sql in stmts {
        rizz_outcomes.push(execute_sql(&engine, sql).is_ok());
    }

    let queries: &[&str] = &[
        "SELECT id, code FROM p ORDER BY id",
        "SELECT id, pid FROM c_restrict ORDER BY id",
        "SELECT id, pcode FROM c_cascade ORDER BY id",
        "SELECT id, pcode FROM c_setnull ORDER BY id",
        "SELECT id, cid FROM gc ORDER BY id",
        "SELECT id, pid FROM tree ORDER BY id",
    ];
    let rizz_tables: Vec<Vec<Vec<String>>> = queries
        .iter()
        .map(|q| {
            query_rows(&engine, q)
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|v| match v {
                            Value::Null => "NULL".to_owned(),
                            v if v.as_i64().is_some() => {
                                v.as_i64().expect("checked integer").to_string()
                            }
                            Value::Text(s) => s.to_string(),
                            other => format!("{other:?}"),
                        })
                        .collect()
                })
                .collect()
        })
        .collect();

    // Run the exact same DDL, DML, and final SELECTs on SQLite with PRAGMA foreign_keys = ON.
    let py = r#"
import json, sqlite3, sys
data = json.load(sys.stdin)
c = sqlite3.connect(":memory:")
c.execute("PRAGMA foreign_keys = ON")
outcomes = []
for sql in data["stmts"]:
    try:
        c.execute(sql)
        outcomes.append(True)
    except Exception:
        outcomes.append(False)
tables = []
for q in data["queries"]:
    rows = []
    for r in c.execute(q).fetchall():
        rows.append(["NULL" if v is None else str(v) for v in r])
    tables.append(rows)
print(json.dumps({"outcomes": outcomes, "tables": tables}))
"#;
    let payload = format!("{{\"stmts\":{:?},\"queries\":{:?}}}", stmts, queries);
    #[allow(clippy::disallowed_methods)]
    let mut child = std::process::Command::new("python3")
        .arg("-c")
        .arg(py)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn python3 sqlite3");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "sqlite3 oracle failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let expected_outcomes_json = format!(
        "\"outcomes\": [{}]",
        rizz_outcomes
            .iter()
            .map(|b| if *b { "true" } else { "false" })
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(
        stdout.contains(&expected_outcomes_json),
        "RizzDB vs SQLite FK statement outcomes differed!\nrizz={rizz_outcomes:?}\nsqlite={stdout}"
    );
    let expected_tables_json = format!(
        "\"tables\": [{}]",
        rizz_tables
            .iter()
            .map(|t| {
                format!(
                    "[{}]",
                    t.iter()
                        .map(|r| format!(
                            "[{}]",
                            r.iter()
                                .map(|c| format!("{c:?}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(
        stdout.contains(&expected_tables_json),
        "RizzDB vs SQLite FK final table state differed!\nrizz={expected_tables_json}\nsqlite={stdout}"
    );
}

#[test]
fn pg_catalog_and_information_schema_introspection() {
    let vfs = Arc::new(SimVfs::new(5701));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE public.users ( \
            id BIGINT PRIMARY KEY, \
            email VARCHAR(255) UNIQUE NOT NULL, \
            age BIGINT DEFAULT 18 CHECK (age >= 0), \
            balance NUMERIC(12, 2) DEFAULT 0.00 \
         )",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX idx_users_age ON public.users (age)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE public.orders ( \
            id BIGINT PRIMARY KEY, \
            user_id BIGINT REFERENCES public.users(id) ON DELETE CASCADE, \
            total NUMERIC(12, 2) NOT NULL \
         )",
    )
    .unwrap();

    // pg_namespace exposes pg_catalog, public, information_schema.
    let ns = query_rows(
        &engine,
        "SELECT nspname FROM pg_catalog.pg_namespace ORDER BY nspname",
    );
    assert_eq!(
        ns,
        vec![
            vec![Value::text("information_schema")],
            vec![Value::text("pg_catalog")],
            vec![Value::text("public")],
        ]
    );

    // pg_class exposes both tables (relkind = 'r') and all indexes (relkind = 'i').
    let tables = query_rows(
        &engine,
        "SELECT relname, relkind, relchecks, relhastriggers \
         FROM pg_catalog.pg_class WHERE relkind = 'r' ORDER BY relname",
    );
    assert_eq!(
        tables,
        vec![
            vec![
                Value::text("orders"),
                Value::text("r"),
                Value::Int64(0),
                Value::Bool(true),
            ],
            vec![
                Value::text("users"),
                Value::text("r"),
                Value::Int64(1),
                Value::Bool(true),
            ],
        ]
    );

    // psql's `\d` asks for the partition root: NULL for a table that is not partitioned.
    let roots = query_rows(
        &engine,
        "SELECT c.relname, pg_catalog.pg_partition_root(c.oid) \
         FROM pg_catalog.pg_class c WHERE c.relname = 'users'",
    );
    assert_eq!(roots, vec![vec![Value::text("users"), Value::Null]]);

    // pg_attribute + format_type + correlated pg_attrdef lookup.
    let cols = query_rows(
        &engine,
        "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) \
                 FROM pg_catalog.pg_attrdef d \
                 WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef) \
         FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         WHERE c.relname = 'users' AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum",
    );
    assert_eq!(
        cols,
        vec![
            vec![
                Value::text("id"),
                Value::text("bigint"),
                Value::Bool(true),
                Value::Null,
            ],
            vec![
                Value::text("email"),
                Value::text("text"),
                Value::Bool(true),
                Value::Null,
            ],
            vec![
                Value::text("age"),
                Value::text("bigint"),
                Value::Bool(false),
                Value::text("18"),
            ],
            vec![
                Value::text("balance"),
                Value::text("numeric(12,2)"),
                Value::Bool(false),
                Value::text("0.00"),
            ],
        ]
    );

    // pg_constraint + pg_get_constraintdef + ::regclass lookup.
    let fks = query_rows(
        &engine,
        "SELECT conname, conrelid::pg_catalog.regclass, confrelid::pg_catalog.regclass, \
                pg_catalog.pg_get_constraintdef(oid, true) \
         FROM pg_catalog.pg_constraint \
         WHERE contype = 'f'",
    );
    assert_eq!(
        fks,
        vec![vec![
            Value::text("orders_user_id_fkey"),
            Value::text("orders"),
            Value::text("users"),
            Value::text("FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE"),
        ]]
    );

    // pg_index + pg_get_indexdef.
    let idxs = query_rows(
        &engine,
        "SELECT c2.relname, i.indisprimary, i.indisunique, pg_catalog.pg_get_indexdef(i.indexrelid, 0, true) \
         FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class c ON c.oid = i.indrelid \
         JOIN pg_catalog.pg_class c2 ON c2.oid = i.indexrelid \
         WHERE c.relname = 'users' \
         ORDER BY i.indisprimary DESC, c2.relname",
    );
    assert_eq!(idxs.len(), 3);
    assert_eq!(idxs[0][0], Value::text("users_pkey"));
    assert_eq!(idxs[0][1], Value::Bool(true));
    assert_eq!(idxs[1][0], Value::text("idx_users_age"));
    assert_eq!(idxs[1][2], Value::Bool(false));
    assert_eq!(idxs[2][0], Value::text("users_email_key"));
    assert_eq!(idxs[2][2], Value::Bool(true));

    // information_schema views.
    let info_tables = query_rows(
        &engine,
        "SELECT table_schema, table_name, table_type \
         FROM information_schema.tables ORDER BY table_name",
    );
    assert_eq!(
        info_tables,
        vec![
            vec![
                Value::text("public"),
                Value::text("orders"),
                Value::text("BASE TABLE"),
            ],
            vec![
                Value::text("public"),
                Value::text("users"),
                Value::text("BASE TABLE"),
            ],
        ]
    );
    let info_ref = query_rows(
        &engine,
        "SELECT constraint_name, delete_rule, update_rule \
         FROM information_schema.referential_constraints",
    );
    assert_eq!(
        info_ref,
        vec![vec![
            Value::text("orders_user_id_fkey"),
            Value::text("CASCADE"),
            Value::text("NO ACTION"),
        ]]
    );
    let info_chk = query_rows(
        &engine,
        "SELECT check_clause FROM information_schema.check_constraints",
    );
    assert_eq!(info_chk, vec![vec![Value::text("(age >= 0)")]]);

    // Session info functions & PG 19 pg_catalog reflection columns.
    let sess = query_rows(
        &engine,
        "SELECT version(), current_database(), current_schema(), current_user, current_schemas(false), current_setting('server_version_num')",
    );
    assert_eq!(sess.len(), 1);
    assert_eq!(sess[0][0], Value::text("PostgreSQL 19.0 (RizzDB)"));
    assert_eq!(sess[0][1], Value::text("rizzdb"));
    assert_eq!(sess[0][2], Value::text("public"));
    assert_eq!(sess[0][3], Value::text("rizzdb"));
    assert_eq!(sess[0][4].pg_text().as_deref(), Some("{public}"));
    assert!(matches!(sess[0][4], Value::Array(_)));
    assert_eq!(sess[0][5], Value::text("190000"));
    let con_flags = query_rows(
        &engine,
        "SELECT conenforced, conperiod FROM pg_catalog.pg_constraint LIMIT 1",
    );
    assert_eq!(con_flags, vec![vec![Value::Bool(true), Value::Bool(false)]]);
    assert!(
        query_rows(
            &engine,
            "SELECT prexcept FROM pg_catalog.pg_publication_rel",
        )
        .is_empty()
    );
    assert!(
        query_rows(
            &engine,
            "SELECT puballsequences FROM pg_catalog.pg_publication",
        )
        .is_empty()
    );

    let prep = rizzdb_query::sql::prepare_sql(
        "SELECT table_name, column_name, ordinal_position \
         FROM information_schema.columns WHERE table_name = $1",
    )
    .unwrap();
    let ro = engine.begin();
    let desc = prep.describe(&ro).unwrap();
    assert_eq!(desc.param_types, vec![Some(rizzdb_core::DataType::Text)]);
    assert_eq!(
        desc.columns,
        Some(vec![
            ("table_name".to_owned(), rizzdb_core::DataType::Text),
            ("column_name".to_owned(), rizzdb_core::DataType::Text),
            ("ordinal_position".to_owned(), rizzdb_core::DataType::Int64),
        ])
    );
    let rs = prep.query(&ro, &[Value::text("orders")]).unwrap();
    assert_eq!(rs.to_rows().len(), 3);
    drop(ro);

    // Snapshot isolation: a reader opened before CREATE TABLE does not observe the new table.
    let before_snap = engine.begin();
    execute_sql(&engine, "CREATE TABLE later_tbl (k BIGINT PRIMARY KEY)").unwrap();
    let prep_later = rizzdb_query::sql::prepare_sql(
        "SELECT table_name FROM information_schema.tables WHERE table_name = 'later_tbl'",
    )
    .unwrap();
    assert!(
        prep_later
            .query(&before_snap, &[])
            .unwrap()
            .to_rows()
            .is_empty()
    );
    drop(before_snap);
    let after_rows = query_rows(
        &engine,
        "SELECT table_name FROM information_schema.tables WHERE table_name = 'later_tbl'",
    );
    assert_eq!(after_rows, vec![vec![Value::text("later_tbl")]]);
}

#[test]
fn sql_union_correlated_subqueries_regex_and_generate_series() {
    let vfs = Arc::new(SimVfs::new(5702));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, flag BOOL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t VALUES (1, 'Alpha', true), (2, 'beta', false), (3, 'Gamma', NULL)",
    )
    .unwrap();

    // UNION deduplicates, UNION ALL keeps duplicates, ORDER BY + LIMIT + OFFSET apply to combined set.
    let u = query_rows(
        &engine,
        "SELECT id FROM t WHERE id <= 2 UNION SELECT id FROM t WHERE id >= 2 ORDER BY 1 DESC LIMIT 2 OFFSET 1",
    );
    assert_eq!(u, vec![vec![Value::Int64(2)], vec![Value::Int64(1)]]);

    let ua = query_rows(
        &engine,
        "SELECT 1 AS n UNION ALL VALUES (1), (2) ORDER BY n",
    );
    assert_eq!(
        ua,
        vec![
            vec![Value::Int32(1)],
            vec![Value::Int32(1)],
            vec![Value::Int32(2)],
        ]
    );

    // Correlated scalar subquery and EXISTS.
    let corr = query_rows(
        &engine,
        "SELECT a.id, (SELECT COUNT(*) FROM t b WHERE b.id <= a.id) AS prefix_cnt \
         FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.id = a.id AND b.flag IS NOT FALSE) \
         ORDER BY a.id",
    );
    assert_eq!(
        corr,
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(3)],
        ]
    );

    // Table function generate_series.
    let gs = query_rows(
        &engine,
        "SELECT s FROM pg_catalog.generate_series(1, 5, 2) AS s ORDER BY s",
    );
    assert_eq!(
        gs,
        vec![
            vec![Value::Int32(1)],
            vec![Value::Int32(3)],
            vec![Value::Int32(5)],
        ]
    );

    // POSIX regex (~, !~, ~*, !~*), ILIKE, and = ANY(ARRAY[...]) / <> ALL(ARRAY[...]).
    let rx = query_rows(
        &engine,
        "SELECT name FROM t \
         WHERE name OPERATOR(pg_catalog.~) '^[A-Z]' AND name ILIKE '%a%' \
           AND id = ANY(ARRAY[1, 3]) AND name <> ALL(ARRAY['Delta']) \
         ORDER BY id",
    );
    assert_eq!(
        rx,
        vec![vec![Value::text("Alpha")], vec![Value::text("Gamma")]]
    );
}

#[test]
fn orm_dialect_extensions_limit_escape_json_and_three_part_refs() {
    let vfs = Arc::new(SimVfs::new(5703));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // SERIAL type alias + string-literal DEFAULT coercion (SQLAlchemy server_default pattern).
    execute_sql(
        &engine,
        "CREATE TABLE public.accounts ( \
            id SERIAL PRIMARY KEY, \
            tag VARCHAR(64) NOT NULL, \
            age BIGINT DEFAULT '21' NOT NULL, \
            bal NUMERIC(10, 2) DEFAULT '12.50' NOT NULL \
         )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO public.accounts (id, tag) VALUES (1, 'pg_alpha'), (2, 'pg_beta'), (3, 'public_ok')",
    )
    .unwrap();
    let def_rows = query_rows(
        &engine,
        "SELECT id, age, bal FROM public.accounts ORDER BY id",
    );
    assert_eq!(def_rows.len(), 3);
    assert_eq!(def_rows[0][1], Value::Int64(21));
    assert_eq!(def_rows[0][2].format_text().unwrap(), "12.50");

    // Parameterized LIMIT $1 OFFSET $2 and expression LIMIT/OFFSET.
    let prep = rizzdb_query::sql::prepare_sql(
        "SELECT public.accounts.id FROM public.accounts ORDER BY public.accounts.id LIMIT $1 OFFSET $2",
    )
    .unwrap();
    let ro = engine.begin();
    let desc = prep.describe(&ro).unwrap();
    assert_eq!(
        desc.param_types,
        vec![
            Some(rizzdb_core::DataType::Int64),
            Some(rizzdb_core::DataType::Int64),
        ]
    );
    let paged = prep
        .query(&ro, &[Value::Int64(1), Value::Int64(1)])
        .unwrap()
        .to_rows();
    assert_eq!(paged, vec![vec![Value::Int32(2)]]);
    drop(ro);

    let expr_lim = query_rows(
        &engine,
        "SELECT id FROM accounts ORDER BY id OFFSET 1 + 0 LIMIT 1 + 1",
    );
    assert_eq!(expr_lim, vec![vec![Value::Int32(2)], vec![Value::Int32(3)]]);

    // LIKE ... ESCAPE and NOT LIKE ... ESCAPE.
    let esc = query_rows(
        &engine,
        "SELECT tag FROM accounts WHERE tag NOT LIKE 'pg/_%' ESCAPE '/' ORDER BY id",
    );
    assert_eq!(esc, vec![vec![Value::text("public_ok")]]);

    // 3-part schema.table.column in JOIN ON + constant-folded CAST($1 AS VARCHAR) + to_regtype/to_regclass/json_build_object.
    let meta = query_rows(
        &engine,
        "SELECT pg_catalog.pg_class.relname, \
                to_regtype('int8'), to_regtype('nonexistent_ext'), \
                to_regclass('accounts') IS NOT NULL, \
                json_build_object('tbl', pg_catalog.pg_class.relname, 'n', 2) \
         FROM pg_catalog.pg_class \
         JOIN pg_catalog.pg_namespace ON pg_catalog.pg_namespace.oid = pg_catalog.pg_class.relnamespace \
         WHERE pg_catalog.pg_class.relkind = 'r'::VARCHAR AND pg_catalog.pg_class.relname = 'accounts'",
    );
    assert_eq!(meta.len(), 1);
    assert_eq!(meta[0][0], Value::text("accounts"));
    assert_eq!(meta[0][1], Value::Int64(20));
    assert_eq!(meta[0][2], Value::Null);
    assert_eq!(meta[0][3], Value::Bool(true));
    assert_eq!(
        meta[0][4].format_text().unwrap(),
        r#"{"n":2,"tbl":"accounts"}"#
    );
}

#[test]
fn concurrent_foreign_keys_prevent_orphans_across_shapes_actions_orders_and_reopen() {
    use rizzdb_core::Error;
    use rizzdb_log::Vfs;
    use rizzdb_query::execute_sql_in_txn;
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0xF02E_1601));
        let cfg = EngineConfig {
            row_storage: storage,
            ..Default::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        // Three parent shapes: primary key, alternate UNIQUE with separate PK, keyless UNIQUE.
        execute_sql(
            &engine,
            "CREATE TABLE par_pk (id BIGINT PRIMARY KEY, tag TEXT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE par_alt (id BIGINT PRIMARY KEY, code BIGINT UNIQUE, tag TEXT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE par_keyless (code BIGINT UNIQUE, tag TEXT)",
        )
        .unwrap();

        // Children for all three actions and parent shapes.
        for (tbl, fk_sql) in [
            ("ch_pk_r", "REFERENCES par_pk(id) ON DELETE RESTRICT"),
            ("ch_pk_c", "REFERENCES par_pk(id) ON DELETE CASCADE"),
            ("ch_pk_n", "REFERENCES par_pk(id) ON DELETE SET NULL"),
            (
                "ch_alt_r",
                "REFERENCES par_alt(code) ON DELETE RESTRICT ON UPDATE RESTRICT",
            ),
            (
                "ch_alt_c",
                "REFERENCES par_alt(code) ON DELETE CASCADE ON UPDATE CASCADE",
            ),
            (
                "ch_alt_n",
                "REFERENCES par_alt(code) ON DELETE SET NULL ON UPDATE SET NULL",
            ),
            (
                "ch_kl_r",
                "REFERENCES par_keyless(code) ON DELETE RESTRICT ON UPDATE RESTRICT",
            ),
        ] {
            execute_sql(
                &engine,
                &format!("CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, pid BIGINT {fk_sql})"),
            )
            .unwrap();
        }
        assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());

        let mut next_k = 1i64;
        // 1. PK DELETE vs child INSERT across RESTRICT / CASCADE / SET NULL and both commit orders.
        for ch in ["ch_pk_r", "ch_pk_c", "ch_pk_n"] {
            for child_first in [true, false] {
                let k = next_k;
                next_k += 1;
                execute_sql(&engine, &format!("INSERT INTO par_pk VALUES ({k}, 'init')")).unwrap();

                let mut t_child = engine.begin();
                let mut t_parent = engine.begin();
                execute_sql_in_txn(&mut t_child, &format!("INSERT INTO {ch} VALUES ({k}, {k})"))
                    .unwrap();
                execute_sql_in_txn(&mut t_parent, &format!("DELETE FROM par_pk WHERE id = {k}"))
                    .unwrap();

                let (c_res, p_res) = if child_first {
                    let c = t_child.commit();
                    let p = t_parent.commit();
                    (c, p)
                } else {
                    let p = t_parent.commit();
                    let c = t_child.commit();
                    (c, p)
                };
                if child_first {
                    assert!(c_res.is_ok(), "first committer (child) must succeed");
                    assert!(
                        matches!(p_res, Err(Error::WriteConflict { .. })),
                        "second committer (parent delete) must conflict, got {p_res:?}"
                    );
                } else {
                    assert!(
                        p_res.is_ok(),
                        "first committer (parent delete) must succeed"
                    );
                    assert!(
                        matches!(c_res, Err(Error::WriteConflict { .. })),
                        "second committer (child insert) must conflict, got {c_res:?}"
                    );
                }
            }
        }

        // 2. Alternate UNIQUE (with PK and keyless) DELETE & unique-key UPDATE vs child INSERT
        //    in both commit orders.
        for (par, ch, seed_sql, is_update) in [
            (
                "par_alt",
                "ch_alt_r",
                "INSERT INTO par_alt VALUES ({k}, {k}, 'init')",
                false,
            ),
            (
                "par_alt",
                "ch_alt_c",
                "INSERT INTO par_alt VALUES ({k}, {k}, 'init')",
                true,
            ),
            (
                "par_alt",
                "ch_alt_n",
                "INSERT INTO par_alt VALUES ({k}, {k}, 'init')",
                true,
            ),
            (
                "par_keyless",
                "ch_kl_r",
                "INSERT INTO par_keyless VALUES ({k}, 'init')",
                false,
            ),
            (
                "par_keyless",
                "ch_kl_r",
                "INSERT INTO par_keyless VALUES ({k}, 'init')",
                true,
            ),
        ] {
            for child_first in [true, false] {
                let k = next_k;
                next_k += 1;
                execute_sql(&engine, &seed_sql.replace("{k}", &k.to_string())).unwrap();

                let mut t_child = engine.begin();
                let mut t_parent = engine.begin();
                execute_sql_in_txn(&mut t_child, &format!("INSERT INTO {ch} VALUES ({k}, {k})"))
                    .unwrap();
                let parent_dml = if is_update {
                    format!("UPDATE {par} SET code = {} WHERE code = {k}", k + 10_000)
                } else {
                    format!("DELETE FROM {par} WHERE code = {k}")
                };
                execute_sql_in_txn(&mut t_parent, &parent_dml).unwrap();

                let (c_res, p_res) = if child_first {
                    let c = t_child.commit();
                    let p = t_parent.commit();
                    (c, p)
                } else {
                    let p = t_parent.commit();
                    let c = t_child.commit();
                    (c, p)
                };
                assert!(
                    !(c_res.is_ok() && p_res.is_ok()),
                    "both child and parent committed on {par}/{ch} (update={is_update}, child_first={child_first})"
                );
                assert!(
                    matches!(
                        if child_first { &p_res } else { &c_res },
                        Err(Error::WriteConflict { .. })
                    ),
                    "expected WriteConflict for second committer"
                );
            }
        }

        // 3. Disjoint keys AND non-key parent UPDATE stay fully concurrent!
        let k_a = next_k;
        let k_b = next_k + 1;
        next_k += 2;
        execute_sql(
            &engine,
            &format!("INSERT INTO par_pk VALUES ({k_a}, 'a'), ({k_b}, 'b')"),
        )
        .unwrap();
        {
            let mut t_child = engine.begin();
            let mut t_parent = engine.begin();
            execute_sql_in_txn(
                &mut t_child,
                &format!("INSERT INTO ch_pk_r VALUES ({k_a}, {k_a})"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut t_parent,
                &format!("DELETE FROM par_pk WHERE id = {k_b}"),
            )
            .unwrap();
            t_child.commit().unwrap();
            t_parent.commit().unwrap();
        }
        {
            let mut t_child = engine.begin();
            let mut t_parent = engine.begin();
            execute_sql_in_txn(
                &mut t_child,
                &format!("INSERT INTO ch_pk_r VALUES ({}, {k_a})", k_a + 1000),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut t_parent,
                &format!("UPDATE par_pk SET tag = 'renamed' WHERE id = {k_a}"),
            )
            .unwrap();
            t_child.commit().unwrap();
            t_parent.commit().unwrap();
        }

        // 4. SAVEPOINT rollback drops the rolled-back key_ref so parent DELETE can commit!
        let k_sp = next_k;
        execute_sql(
            &engine,
            &format!("INSERT INTO par_pk VALUES ({k_sp}, 'sp')"),
        )
        .unwrap();
        {
            let mut t_child = engine.begin();
            let mut t_parent = engine.begin();
            let sp = t_child.savepoint();
            execute_sql_in_txn(
                &mut t_child,
                &format!("INSERT INTO ch_pk_r VALUES ({k_sp}, {k_sp})"),
            )
            .unwrap();
            t_child.rollback_to(sp);
            execute_sql_in_txn(
                &mut t_parent,
                &format!("DELETE FROM par_pk WHERE id = {k_sp}"),
            )
            .unwrap();
            t_child.commit().unwrap();
            t_parent.commit().unwrap();
        }

        // 5. Reopen engine and assert ZERO orphaned non-null foreign keys across every child table.
        drop(engine);
        let reopened = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        for (ch, par, pcol) in [
            ("ch_pk_r", "par_pk", "id"),
            ("ch_pk_c", "par_pk", "id"),
            ("ch_pk_n", "par_pk", "id"),
            ("ch_alt_r", "par_alt", "code"),
            ("ch_alt_c", "par_alt", "code"),
            ("ch_alt_n", "par_alt", "code"),
            ("ch_kl_r", "par_keyless", "code"),
        ] {
            let orphans = query_rows(
                &reopened,
                &format!(
                    "SELECT c.id, c.pid FROM {ch} c \
                     WHERE c.pid IS NOT NULL \
                       AND NOT EXISTS (SELECT 1 FROM {par} p WHERE p.{pcol} = c.pid)"
                ),
            );
            assert!(
                orphans.is_empty(),
                "[{storage:?}] orphaned FK rows in {ch} referencing {par}.{pcol}: {orphans:?}"
            );
        }
    }
}

#[test]
fn truncate_preserves_defaults_checks_and_foreign_keys_across_layouts_evolution_and_reopen() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4109));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE parents (id BIGINT PRIMARY KEY, code TEXT NOT NULL UNIQUE)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO parents VALUES (1, 'p1')").unwrap();

        // Keyed table with a dropped leading column (shifting every live slot), DEFAULT, CHECK,
        // external FK, self-referencing FK, and an ALTER TABLE ADD COLUMN default.
        execute_sql(
            &engine,
            "CREATE TABLE items (\
                drop_me BIGINT, \
                id BIGINT PRIMARY KEY, \
                pid BIGINT NOT NULL REFERENCES parents(id), \
                self_id BIGINT REFERENCES items(id), \
                qty BIGINT NOT NULL DEFAULT 7 CHECK (qty > 0)\
            )",
        )
        .unwrap();
        execute_sql(&engine, "ALTER TABLE items DROP COLUMN drop_me").unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE items ADD COLUMN note TEXT NOT NULL DEFAULT 'added''s'",
        )
        .unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE items ADD COLUMN price DECIMAL(10, 2) NOT NULL DEFAULT 12.50",
        )
        .unwrap();

        // Keyless table with UNIQUE, dropped leading column, DEFAULT, CHECK, external FK, and
        // self-referencing FK targeting its UNIQUE column.
        execute_sql(
            &engine,
            "CREATE TABLE keyless_items (\
                obsolete TEXT, \
                code TEXT NOT NULL UNIQUE, \
                pcode TEXT NOT NULL REFERENCES parents(code), \
                parent_code TEXT REFERENCES keyless_items(code), \
                qty BIGINT NOT NULL DEFAULT 5 CHECK (qty >= 1)\
            )",
        )
        .unwrap();
        execute_sql(&engine, "ALTER TABLE keyless_items DROP COLUMN obsolete").unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE keyless_items ADD COLUMN active BOOL NOT NULL DEFAULT TRUE",
        )
        .unwrap();

        let assert_contract = |eng: &Engine, stage: &str| {
            // Keyed table: valid inserts use preserved DEFAULTs and self/external FKs.
            execute_sql(eng, "INSERT INTO items (id, pid) VALUES (10, 1)").unwrap();
            execute_sql(
                eng,
                "INSERT INTO items (id, pid, self_id) VALUES (11, 1, 10)",
            )
            .unwrap();
            assert_eq!(
                query_rows(
                    eng,
                    "SELECT id, pid, self_id, qty, note, price FROM items ORDER BY id"
                ),
                vec![
                    vec![
                        Value::Int64(10),
                        Value::Int64(1),
                        Value::Null,
                        Value::Int64(7),
                        Value::text("added's"),
                        Value::decimal(1250, 2).unwrap(),
                    ],
                    vec![
                        Value::Int64(11),
                        Value::Int64(1),
                        Value::Int64(10),
                        Value::Int64(7),
                        Value::text("added's"),
                        Value::decimal(1250, 2).unwrap(),
                    ],
                ],
                "[{storage:?} {stage}] keyed defaults/FK mismatch"
            );

            // Keyed table: invalid inserts return the same error variants before and after TRUNCATE.
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO items (id, pid, qty) VALUES (12, 1, -1)"),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] CHECK must reject qty = -1"
            );
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO items (id, pid) VALUES (13, 999)"),
                    Err(Error::ForeignKeyViolation(_))
                ),
                "[{storage:?} {stage}] external FK must reject missing parent"
            );
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        "INSERT INTO items (id, pid, self_id) VALUES (14, 1, 999)"
                    ),
                    Err(Error::ForeignKeyViolation(_))
                ),
                "[{storage:?} {stage}] self FK must reject missing self parent"
            );
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO items (id, pid, qty) VALUES (15, 1, NULL)"),
                    Err(Error::NullViolation { .. })
                ),
                "[{storage:?} {stage}] NOT NULL must reject NULL qty"
            );
            assert!(
                matches!(
                    execute_sql(eng, "DELETE FROM items WHERE id = 10"),
                    Err(Error::ForeignKeyViolation(_))
                ),
                "[{storage:?} {stage}] self FK must reject deleting referenced row 10"
            );
            execute_sql(eng, "UPDATE items SET qty = 20 WHERE id = 11").unwrap();
            execute_sql(eng, "UPDATE items SET qty = DEFAULT WHERE id = 11").unwrap();
            assert_eq!(
                query_rows(eng, "SELECT qty FROM items WHERE id = 11"),
                vec![vec![Value::Int64(7)]],
                "[{storage:?} {stage}] UPDATE SET qty = DEFAULT must restore 7"
            );

            // Keyless table: valid inserts preserve defaults, UNIQUE, CHECK, external & self FK.
            execute_sql(
                eng,
                "INSERT INTO keyless_items (code, pcode) VALUES ('k1', 'p1')",
            )
            .unwrap();
            execute_sql(
                eng,
                "INSERT INTO keyless_items (code, pcode, parent_code) VALUES ('k2', 'p1', 'k1')",
            )
            .unwrap();
            assert_eq!(
                query_rows(
                    eng,
                    "SELECT code, pcode, parent_code, qty, active FROM keyless_items ORDER BY code"
                ),
                vec![
                    vec![
                        Value::text("k1"),
                        Value::text("p1"),
                        Value::Null,
                        Value::Int64(5),
                        Value::Bool(true),
                    ],
                    vec![
                        Value::text("k2"),
                        Value::text("p1"),
                        Value::text("k1"),
                        Value::Int64(5),
                        Value::Bool(true),
                    ],
                ],
                "[{storage:?} {stage}] keyless defaults/FK mismatch"
            );
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        "INSERT INTO keyless_items (code, pcode, qty) VALUES ('k3', 'p1', 0)"
                    ),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] keyless CHECK must reject qty = 0"
            );
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        "INSERT INTO keyless_items (code, pcode) VALUES ('k4', 'missing')"
                    ),
                    Err(Error::ForeignKeyViolation(_))
                ),
                "[{storage:?} {stage}] keyless external FK must reject missing parent"
            );
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        "INSERT INTO keyless_items (code, pcode, parent_code) VALUES ('k5', 'p1', 'nope')"
                    ),
                    Err(Error::ForeignKeyViolation(_))
                ),
                "[{storage:?} {stage}] keyless self FK must reject missing self parent"
            );
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        "INSERT INTO keyless_items (code, pcode) VALUES ('k1', 'p1')"
                    ),
                    Err(Error::UniqueViolation { .. })
                ),
                "[{storage:?} {stage}] keyless UNIQUE must reject duplicate code"
            );

            // External parent cannot be truncated while referenced.
            assert!(
                matches!(
                    execute_sql(eng, "TRUNCATE TABLE parents"),
                    Err(Error::Unsupported { .. })
                ),
                "[{storage:?} {stage}] TRUNCATE parents must fail while referenced"
            );
        };

        assert_contract(&engine, "before-truncate");

        execute_sql(&engine, "TRUNCATE TABLE items").unwrap();
        execute_sql(&engine, "TRUNCATE TABLE keyless_items").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id FROM items"),
            Vec::<Vec<Value>>::new()
        );
        assert_eq!(
            query_rows(&engine, "SELECT code FROM keyless_items"),
            Vec::<Vec<Value>>::new()
        );
        assert_contract(&engine, "after-truncate");

        // Reopen via WAL replay without checkpointing first.
        execute_sql(&engine, "TRUNCATE TABLE items").unwrap();
        execute_sql(&engine, "TRUNCATE TABLE keyless_items").unwrap();
        drop(engine);
        let reopened_wal = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        assert_contract(&reopened_wal, "after-wal-reopen");

        // Checkpoint + reopen, then truncate and verify again.
        reopened_wal.checkpoint_flushing().unwrap();
        drop(reopened_wal);
        let reopened_ckpt = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        execute_sql(&reopened_ckpt, "TRUNCATE TABLE items").unwrap();
        execute_sql(&reopened_ckpt, "TRUNCATE TABLE keyless_items").unwrap();
        assert_contract(&reopened_ckpt, "after-checkpoint-reopen");
    }
}

#[test]
fn upsert_proposed_row_validation_and_cardinality_matches_postgres() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4211));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg).unwrap();

        execute_sql(&engine, "CREATE TABLE parents (id BIGINT PRIMARY KEY)").unwrap();
        execute_sql(&engine, "INSERT INTO parents VALUES (1)").unwrap();

        // Keyed table with PK, secondary UNIQUE, NOT NULL, CHECK, and FK.
        execute_sql(
            &engine,
            "CREATE TABLE items (\
                id BIGINT PRIMARY KEY, \
                code TEXT NOT NULL UNIQUE, \
                qty BIGINT NOT NULL CHECK (qty > 0), \
                pid BIGINT REFERENCES parents(id), \
                tag TEXT\
            )",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO items VALUES (1, 'a', 10, 1, 'init')").unwrap();

        // Keyless table with UNIQUE arbiter, NOT NULL, and CHECK.
        execute_sql(
            &engine,
            "CREATE TABLE keyless_items (\
                code TEXT NOT NULL UNIQUE, \
                qty BIGINT NOT NULL CHECK (qty > 0)\
            )",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO keyless_items VALUES ('k1', 10)").unwrap();

        // 1. Proposed NOT NULL and CHECK are validated BEFORE conflict handling, even on DO NOTHING
        //    and even when DO UPDATE SET would overwrite the invalid proposed column.
        for bad_sql in [
            "INSERT INTO items VALUES (1, 'b', -5, 1, 'x') ON CONFLICT (id) DO NOTHING",
            "INSERT INTO items VALUES (1, 'b', -5, 1, 'x') ON CONFLICT (id) DO UPDATE SET qty = 20",
            "INSERT INTO items VALUES (9, 'a', -5, 1, 'x') ON CONFLICT (code) DO NOTHING",
            "INSERT INTO items VALUES (9, 'a', -5, 1, 'x') ON CONFLICT (code) DO UPDATE SET qty = 20",
            "INSERT INTO keyless_items VALUES ('k1', -5) ON CONFLICT (code) DO NOTHING",
            "INSERT INTO keyless_items VALUES ('k1', -5) ON CONFLICT (code) DO UPDATE SET qty = 20",
        ] {
            let err = execute_sql(&engine, bad_sql);
            assert!(
                matches!(err, Err(Error::CheckViolation(_))),
                "[{storage:?}] expected CheckViolation for `{bad_sql}`, got {err:?}"
            );
        }
        for null_sql in [
            "INSERT INTO items VALUES (1, 'b', NULL, 1, 'x') ON CONFLICT (id) DO NOTHING",
            "INSERT INTO items VALUES (1, 'b', NULL, 1, 'x') ON CONFLICT (id) DO UPDATE SET qty = 20",
            "INSERT INTO items VALUES (9, 'a', NULL, 1, 'x') ON CONFLICT (code) DO NOTHING",
            "INSERT INTO keyless_items VALUES ('k1', NULL) ON CONFLICT (code) DO UPDATE SET qty = 20",
        ] {
            let err = execute_sql(&engine, null_sql);
            assert!(
                matches!(err, Err(Error::NullViolation { .. })),
                "[{storage:?}] expected NullViolation for `{null_sql}`, got {err:?}"
            );
        }

        // 2. Foreign-key checks still apply only to rows actually inserted or updated (NOT skipped
        //    DO NOTHING rows or proposed FK values overwritten by DO UPDATE SET).
        let SqlResult::Affected(0) = execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 'x', 5, 999, 'skip') ON CONFLICT (id) DO NOTHING",
        )
        .unwrap() else {
            panic!("expected Affected(0)");
        };
        let SqlResult::Affected(1) = execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 'x', 5, 999, 'ok') \
             ON CONFLICT (id) DO UPDATE SET qty = 15, pid = 1",
        )
        .unwrap() else {
            panic!("expected Affected(1)");
        };
        assert_eq!(
            query_rows(&engine, "SELECT id, qty, pid FROM items WHERE id = 1"),
            vec![vec![Value::Int64(1), Value::Int64(15), Value::Int64(1)]]
        );

        // 3. Cardinality violation (SQLSTATE 21000) across PK, secondary UNIQUE, keyless UNIQUE,
        //    existing targets, same-statement inserted targets, moved secondary arbiter keys, and
        //    WHERE true followed by WHERE false.
        for dup_sql in [
            // Existing target updated twice via PK
            "INSERT INTO items VALUES (2, 'b', 5, 1, 'ok'), (1, 'a', 20, 1, 'u1'), (1, 'a', 30, 1, 'u2') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty RETURNING id, qty",
            // Newly inserted row hit by a later DO UPDATE in the same statement
            "INSERT INTO items VALUES (2, 'b', 20, 1, 'ins'), (2, 'c', 30, 1, 'upd') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty RETURNING id, qty",
            // Secondary UNIQUE arbiter updated twice
            "INSERT INTO items VALUES (9, 'a', 20, 1, 'u1'), (10, 'a', 30, 1, 'u2') \
             ON CONFLICT (code) DO UPDATE SET qty = EXCLUDED.qty",
            // Secondary UNIQUE arbiter moved from 'a' -> 'z', then second row hits 'z'
            "INSERT INTO items VALUES (9, 'a', 20, 1, 'm1'), (10, 'z', 30, 1, 'm2') \
             ON CONFLICT (code) DO UPDATE SET code = 'z', qty = EXCLUDED.qty",
            // WHERE true updates row 1, then second row hits row 1 even with WHERE false -> 21000
            "INSERT INTO items VALUES (1, 'a', 25, 1, 'take'), (1, 'a', 35, 1, 'skip') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty WHERE EXCLUDED.tag = 'take'",
            // Row inserted earlier in statement then hit by DO UPDATE even with WHERE false -> 21000
            "INSERT INTO items VALUES (4, 'd', 20, 1, 'skip'), (4, 'd', 30, 1, 'skip') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty WHERE EXCLUDED.tag = 'take'",
            // Keyless table UNIQUE arbiter updated twice
            "INSERT INTO keyless_items VALUES ('k2', 5), ('k1', 20), ('k1', 30) \
             ON CONFLICT (code) DO UPDATE SET qty = EXCLUDED.qty",
        ] {
            let err = execute_sql(&engine, dup_sql);
            assert!(
                matches!(err, Err(Error::CardinalityViolation { .. })),
                "[{storage:?}] expected CardinalityViolation for `{dup_sql}`, got {err:?}"
            );
        }

        // Verify full statement rollback: none of the failed statements inserted row 2/4/k2 or
        // mutated row 1/k1.
        assert_eq!(
            query_rows(&engine, "SELECT id, code, qty FROM items ORDER BY id"),
            vec![vec![Value::Int64(1), Value::text("a"), Value::Int64(15)]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT code, qty FROM keyless_items ORDER BY code"),
            vec![vec![Value::text("k1"), Value::Int64(10)]]
        );

        // Explicit transaction statement rollback: earlier txn write survives while failed upsert
        // rolls back cleanly.
        let mut tx = engine.begin();
        execute_sql_in_txn(&mut tx, "INSERT INTO items VALUES (5, 'e', 50, 1, 'kept')").unwrap();
        let err = execute_sql_in_txn(
            &mut tx,
            "INSERT INTO items VALUES (6, 'f', 60, 1, 'rb'), (1, 'a', 20, 1, 'u1'), (1, 'a', 30, 1, 'u2') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty",
        );
        assert!(matches!(err, Err(Error::CardinalityViolation { .. })));
        tx.commit().unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, qty FROM items ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(15)],
                vec![Value::Int64(5), Value::Int64(50)],
            ]
        );

        // 4. Allowed cases matching PG 16:
        //    - DO UPDATE WHERE false then WHERE true on the same existing row updates once and
        //      RETURNING emits only the updated row.
        let SqlResult::Query(rs) = execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 'a', 20, 1, 'skip'), (1, 'a', 30, 1, 'take') \
             ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty WHERE EXCLUDED.tag = 'take' \
             RETURNING id, qty",
        )
        .unwrap() else {
            panic!("expected RETURNING result set");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1), Value::Int64(30)]]);

        //    - DO NOTHING with duplicate proposed keys inserts the first and ignores the second.
        let SqlResult::Query(rs) = execute_sql(
            &engine,
            "INSERT INTO items VALUES (7, 'g', 70, 1, 'first'), (7, 'g', 80, 1, 'second') \
             ON CONFLICT (id) DO NOTHING RETURNING id, qty",
        )
        .unwrap() else {
            panic!("expected RETURNING result set");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(7), Value::Int64(70)]]);
    }
}

#[test]
fn create_table_unique_collision_is_atomic_with_and_without_if_not_exists() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4321));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE existing_t (id BIGINT PRIMARY KEY, k TEXT NOT NULL)",
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX shared_u_name ON existing_t (k)").unwrap();

        // Collision on 1st UNIQUE constraint name fails with TableExists (42P07) and leaves no
        // visible table or stray 2nd unique index.
        let err1 = execute_sql(
            &engine,
            "CREATE TABLE ghost1 (\
                id BIGINT PRIMARY KEY, \
                a TEXT NOT NULL, \
                b TEXT NOT NULL, \
                CONSTRAINT shared_u_name UNIQUE (a), \
                CONSTRAINT ghost1_b_u UNIQUE (b)\
            )",
        );
        assert!(matches!(err1, Err(Error::TableExists { .. })), "{err1:?}");
        assert!(matches!(
            execute_sql(&engine, "SELECT * FROM ghost1"),
            Err(Error::UnknownTableName { .. })
        ));
        assert!(
            engine
                .begin_read_only()
                .index("public", "ghost1_b_u")
                .is_none()
        );

        // Retrying with IF NOT EXISTS STILL fails with TableExists (does NOT silently succeed or
        // allow duplicates into a half-created table).
        let err1_ine = execute_sql(
            &engine,
            "CREATE TABLE IF NOT EXISTS ghost1 (\
                id BIGINT PRIMARY KEY, \
                a TEXT NOT NULL, \
                CONSTRAINT shared_u_name UNIQUE (a)\
            )",
        );
        assert!(
            matches!(err1_ine, Err(Error::TableExists { .. })),
            "{err1_ine:?}"
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT * FROM ghost1"),
            Err(Error::UnknownTableName { .. })
        ));

        // Collision on 2nd UNIQUE constraint name also leaves neither table nor 1st index.
        let err2 = execute_sql(
            &engine,
            "CREATE TABLE ghost2 (\
                id BIGINT PRIMARY KEY, \
                a TEXT NOT NULL, \
                b TEXT NOT NULL, \
                CONSTRAINT ghost2_a_u UNIQUE (a), \
                CONSTRAINT shared_u_name UNIQUE (b)\
            )",
        );
        assert!(matches!(err2, Err(Error::TableExists { .. })), "{err2:?}");
        assert!(matches!(
            execute_sql(&engine, "SELECT * FROM ghost2"),
            Err(Error::UnknownTableName { .. })
        ));
        assert!(
            engine
                .begin_read_only()
                .index("public", "ghost2_a_u")
                .is_none()
        );

        // Duplicate explicit UNIQUE constraint names within the same CREATE TABLE also fail
        // atomically.
        let err_dup = execute_sql(
            &engine,
            "CREATE TABLE ghost3 (\
                id BIGINT PRIMARY KEY, \
                a TEXT NOT NULL, \
                b TEXT NOT NULL, \
                CONSTRAINT dup_u UNIQUE (a), \
                CONSTRAINT dup_u UNIQUE (b)\
            )",
        );
        assert!(
            matches!(err_dup, Err(Error::TableExists { .. })),
            "{err_dup:?}"
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT * FROM ghost3"),
            Err(Error::UnknownTableName { .. })
        ));

        // Valid CREATE TABLE with multiple UNIQUE constraints (plus keyless table with UNIQUE)
        // enforces every constraint immediately and survives reopen.
        execute_sql(
            &engine,
            "CREATE TABLE good_t (\
                id BIGINT PRIMARY KEY, \
                a TEXT NOT NULL, \
                b TEXT NOT NULL, \
                CONSTRAINT good_a_u UNIQUE (a), \
                CONSTRAINT good_b_u UNIQUE (b)\
            )",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO good_t VALUES (1, 'a1', 'b1')").unwrap();
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO good_t VALUES (2, 'a1', 'b2')"),
            Err(Error::UniqueViolation { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO good_t VALUES (3, 'a3', 'b1')"),
            Err(Error::UniqueViolation { .. })
        ));

        execute_sql(
            &engine,
            "CREATE TABLE good_keyless (code TEXT NOT NULL UNIQUE, val BIGINT NOT NULL)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO good_keyless VALUES ('k1', 1)").unwrap();
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO good_keyless VALUES ('k1', 2)"),
            Err(Error::UniqueViolation { .. })
        ));

        // IF NOT EXISTS on an already-existing table is a clean no-op.
        execute_sql(
            &engine,
            "CREATE TABLE IF NOT EXISTS good_t (id BIGINT PRIMARY KEY, CONSTRAINT shared_u_name UNIQUE (id))",
        )
        .unwrap();

        // Reopen and verify failed ghosts stayed absent while `good_t` and `good_keyless` still
        // enforce all UNIQUE constraints.
        drop(engine);
        let reopened = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        assert!(matches!(
            execute_sql(&reopened, "SELECT * FROM ghost1"),
            Err(Error::UnknownTableName { .. })
        ));
        assert!(matches!(
            execute_sql(&reopened, "SELECT * FROM ghost2"),
            Err(Error::UnknownTableName { .. })
        ));
        assert!(matches!(
            execute_sql(&reopened, "INSERT INTO good_t VALUES (4, 'a1', 'b4')"),
            Err(Error::UniqueViolation { .. })
        ));
        assert!(matches!(
            execute_sql(&reopened, "INSERT INTO good_t VALUES (5, 'a5', 'b1')"),
            Err(Error::UniqueViolation { .. })
        ));
        assert!(matches!(
            execute_sql(&reopened, "INSERT INTO good_keyless VALUES ('k1', 3)"),
            Err(Error::UniqueViolation { .. })
        ));
    }
}

#[test]
fn check_constraints_stay_bound_across_rename_reuse_introspection_and_reopen() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(4419));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE ledger (\
                id BIGINT PRIMARY KEY, \
                amount BIGINT NOT NULL CHECK (amount > 0), \
                \"cap limit\" INT NOT NULL, \
                tag TEXT NOT NULL CHECK (tag <> 'tag'), \
                CONSTRAINT ck_multi CHECK (amount <= \"cap limit\")\
            )",
        )
        .unwrap();

        // Rename `amount` -> `total`, `"cap limit"` -> `max cap`, `tag` -> `label`, then reuse
        // old name `amount` as a new unconstrained column!
        execute_sql(&engine, "ALTER TABLE ledger RENAME COLUMN amount TO total").unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE ledger RENAME COLUMN \"cap limit\" TO \"max cap\"",
        )
        .unwrap();
        execute_sql(&engine, "ALTER TABLE ledger RENAME COLUMN tag TO label").unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE ledger ADD COLUMN amount BIGINT NOT NULL DEFAULT -99",
        )
        .unwrap();

        let assert_behavior = |eng: &Engine, stage: &str, base_id: i64| {
            // Valid insert: `total > 0`, `total <= "max cap"`, `label <> 'tag'`, while the new
            // `amount` column holds -99 (no longer constrained!).
            execute_sql(
                eng,
                &format!(
                    "INSERT INTO ledger (id, total, \"max cap\", label) VALUES ({base_id}, 10, 20, 'ok')"
                ),
            )
            .unwrap();
            // `label = 'tag'` must still be rejected (string literal `'tag'` was NOT rewritten!).
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        &format!(
                            "INSERT INTO ledger (id, total, \"max cap\", label) VALUES ({}, 10, 20, 'tag')",
                            base_id + 1
                        )
                    ),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] string literal 'tag' must stay intact in CHECK"
            );
            // Negative `total` must be rejected even when new `amount` is positive!
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        &format!(
                            "INSERT INTO ledger (id, total, \"max cap\", label, amount) VALUES ({}, -5, 20, 'ok', 100)",
                            base_id + 2
                        )
                    ),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] negative total must fail CHECK"
            );
            // Multi-column CHECK (`total <= "max cap"`) must still bind to renamed columns.
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        &format!(
                            "INSERT INTO ledger (id, total, \"max cap\", label) VALUES ({}, 25, 20, 'ok')",
                            base_id + 3
                        )
                    ),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] multi-column CHECK must reject total > \"max cap\""
            );
            // UPDATE violating renamed CHECK fails; UPDATE changing unconstrained `amount` passes.
            assert!(
                matches!(
                    execute_sql(
                        eng,
                        &format!("UPDATE ledger SET total = -1 WHERE id = {base_id}")
                    ),
                    Err(Error::CheckViolation(_))
                ),
                "[{storage:?} {stage}] UPDATE total = -1 must fail CHECK"
            );
            execute_sql(
                eng,
                &format!("UPDATE ledger SET amount = -500 WHERE id = {base_id}"),
            )
            .unwrap();

            // Introspection reports the renamed column names in both pg_catalog and
            // information_schema.
            let defs = query_rows(
                eng,
                "SELECT pg_get_constraintdef(oid) \
                 FROM pg_catalog.pg_constraint \
                 WHERE contype = 'c' \
                 ORDER BY conname",
            );
            let def_texts: Vec<String> = defs
                .into_iter()
                .map(|r| match &r[0] {
                    Value::Text(s) => s.to_string(),
                    other => panic!("expected Text, got {other:?}"),
                })
                .collect();
            assert!(
                def_texts.iter().any(|d| d.contains("total > 0")),
                "[{storage:?} {stage}] pg_get_constraintdef missing `total > 0`: {def_texts:?}"
            );
            assert!(
                def_texts.iter().any(|d| d.contains("total <= \"max cap\"")),
                "[{storage:?} {stage}] pg_get_constraintdef missing multi-col rename: {def_texts:?}"
            );
            assert!(
                def_texts.iter().any(|d| d.contains("label <> 'tag'")),
                "[{storage:?} {stage}] pg_get_constraintdef missing `label <> 'tag'`: {def_texts:?}"
            );

            let info_checks = query_rows(
                eng,
                "SELECT check_clause FROM information_schema.check_constraints ORDER BY constraint_name",
            );
            assert_eq!(info_checks.len(), 3);
        };

        assert_behavior(&engine, "live", 1);

        // Reopen via WAL replay without checkpointing.
        drop(engine);
        let reopened_wal = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        assert_behavior(&reopened_wal, "wal-reopen", 10);

        // Checkpoint + reopen.
        reopened_wal.checkpoint_flushing().unwrap();
        drop(reopened_wal);
        let reopened_ckpt = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        assert_behavior(&reopened_ckpt, "ckpt-reopen", 20);

        // Dropping the renamed checked column `total` is rejected, while dropping the reused old
        // column `amount` succeeds.
        assert!(execute_sql(&reopened_ckpt, "ALTER TABLE ledger DROP COLUMN total").is_err());
        execute_sql(&reopened_ckpt, "ALTER TABLE ledger DROP COLUMN amount").unwrap();

        // Mixed-case quoted identifier (`"Cost"`) alongside lowercase `cost`, and SQL keyword
        // (`"select"`): RENAME COLUMN must double-quote both so CHECK never binds to lowercase
        // `cost` or fails to parse.
        execute_sql(
            &reopened_ckpt,
            "CREATE TABLE quote_ck (id BIGINT PRIMARY KEY, x BIGINT CHECK (x > 0), cost BIGINT)",
        )
        .unwrap();
        execute_sql(
            &reopened_ckpt,
            "ALTER TABLE quote_ck RENAME COLUMN x TO \"Cost\"",
        )
        .unwrap();
        assert!(
            matches!(
                execute_sql(
                    &reopened_ckpt,
                    "INSERT INTO quote_ck (id, \"Cost\", cost) VALUES (1, -999, 10)"
                ),
                Err(Error::CheckViolation(_))
            ),
            "[{storage:?}] CHECK on renamed mixed-case \"Cost\" must not bind to lowercase cost"
        );
        execute_sql(
            &reopened_ckpt,
            "INSERT INTO quote_ck (id, \"Cost\", cost) VALUES (1, 5, -999)",
        )
        .unwrap();
        assert!(
            execute_sql(&reopened_ckpt, "ALTER TABLE quote_ck DROP COLUMN \"Cost\"").is_err(),
            "[{storage:?}] DROP COLUMN \"Cost\" must be blocked by CHECK"
        );
        execute_sql(
            &reopened_ckpt,
            "ALTER TABLE quote_ck RENAME COLUMN \"Cost\" TO \"select\"",
        )
        .unwrap();
        assert!(
            matches!(
                execute_sql(
                    &reopened_ckpt,
                    "INSERT INTO quote_ck (id, \"select\", cost) VALUES (2, -1, 10)"
                ),
                Err(Error::CheckViolation(_))
            ),
            "[{storage:?}] CHECK on renamed keyword \"select\" must still enforce"
        );
        execute_sql(
            &reopened_ckpt,
            "INSERT INTO quote_ck (id, \"select\", cost) VALUES (2, 7, -1)",
        )
        .unwrap();
    }
}

#[test]
fn wide_decimal_128bit_precision_across_storage_indexes_aggregates_and_reopen() {
    use rizzdb_core::Error;
    use rizzdb_log::{SimVfs, Vfs};
    use rizzdb_txn::{EngineConfig, Maintenance, RowStorage};
    use std::sync::Arc;

    let fmt_dec = |v: &Value| match v {
        Value::Decimal(d) => d.to_string(),
        other => panic!("expected Decimal, got {other:?}"),
    };

    // Invalid DECIMAL / NUMERIC precision & scale return InvalidParameterValue (SQLSTATE 22023).
    let tmp = Engine::create(Arc::new(SimVfs::new(40)), EngineConfig::default()).unwrap();
    for bad_ddl in [
        "CREATE TABLE b1 (x DECIMAL(0, 0))",
        "CREATE TABLE b2 (x DECIMAL(39, 0))",
        "CREATE TABLE b3 (x NUMERIC(5, 6))",
        "CREATE TABLE b4 (x DECIMAL(-1, 0))",
        "CREATE TABLE b5 (x NUMERIC(10, -2))",
        "SELECT 1::numeric(39, 0)",
        "SELECT 1::decimal(0, 0)",
    ] {
        let err = execute_sql(&tmp, bad_ddl).unwrap_err();
        assert!(
            matches!(err, Error::InvalidParameterValue { .. }),
            "{bad_ddl}: expected InvalidParameterValue, got {err:?}"
        );
    }

    // Exact 25-digit and 38-digit arithmetic & overflow checks.
    let rows = query_rows(
        &tmp,
        "SELECT 12345678901234567890.12345::numeric(25, 5) + 0.87655::numeric(25, 5)",
    );
    assert_eq!(fmt_dec(&rows[0][0]), "12345678901234567891.00000");

    let rows38 = query_rows(
        &tmp,
        "SELECT 9999999999999999999999999999.9999999999::numeric(38, 10) - 0.0000000001::numeric(38, 10)",
    );
    assert_eq!(
        fmt_dec(&rows38[0][0]),
        "9999999999999999999999999999.9999999998"
    );

    let ov = execute_sql(
        &tmp,
        "SELECT 99999999999999999999999999999999999999::numeric(38, 0) + 1::numeric(38, 0)",
    )
    .unwrap_err();
    assert!(
        matches!(ov, Error::NumericOverflow),
        "expected NumericOverflow, got {ov:?}"
    );

    // End-to-end across LSM (row) and Column storage: PK, ordered index, unique index,
    // predicates, ORDER BY, SUM/AVG/MIN/MAX, WAL reopen, and checkpoint reopen.
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(41));
        let cfg = EngineConfig {
            row_storage: storage,
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE big_ledger ( \
                id DECIMAL(25, 5) PRIMARY KEY, \
                amount DECIMAL(38, 10) NOT NULL, \
                tag DECIMAL(22, 2) UNIQUE \
            )",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX big_ledger_amount_idx ON big_ledger (amount DESC)",
        )
        .unwrap();

        execute_sql(
            &engine,
            "INSERT INTO big_ledger VALUES \
                (12345678901234567890.12345,  100000000000000000000000000.1234567890,  10000000000000000000.01), \
                (-12345678901234567890.12345, -50000000000000000000000000.0234567890, -10000000000000000000.01), \
                (0.00001,                     250000000000000000000000000.0000000000,  0.50), \
                (12345678901234567891.00000,  0.0000000001,                            NULL)",
        )
        .unwrap();

        // Unique constraint on wide decimal rejects duplicates.
        assert!(
            execute_sql(
                &engine,
                "INSERT INTO big_ledger VALUES (1.00000, 1.0000000000, 10000000000000000000.01)"
            )
            .is_err()
        );

        let verify = |eng: &Engine, stage: &str| {
            // PK lookup + ORDER BY ASC on wide DECIMAL PK.
            let ordered = query_rows(eng, "SELECT id, amount FROM big_ledger ORDER BY id ASC");
            assert_eq!(ordered.len(), 4, "[{storage:?} {stage}]");
            assert_eq!(fmt_dec(&ordered[0][0]), "-12345678901234567890.12345");
            assert_eq!(fmt_dec(&ordered[1][0]), "0.00001");
            assert_eq!(fmt_dec(&ordered[2][0]), "12345678901234567890.12345");
            assert_eq!(fmt_dec(&ordered[3][0]), "12345678901234567891.00000");

            // Exact predicate pushdown / index lookup on wide DECIMAL.
            let eq = query_rows(
                eng,
                "SELECT id FROM big_ledger WHERE id = 12345678901234567890.12345",
            );
            assert_eq!(eq.len(), 1, "[{storage:?} {stage}]");
            assert_eq!(fmt_dec(&eq[0][0]), "12345678901234567890.12345");

            let gt = query_rows(
                eng,
                "SELECT id FROM big_ledger WHERE amount > 100000000000000000000000000.0000000000 ORDER BY id",
            );
            assert_eq!(gt.len(), 2, "[{storage:?} {stage}]");
            assert_eq!(fmt_dec(&gt[0][0]), "0.00001");
            assert_eq!(fmt_dec(&gt[1][0]), "12345678901234567890.12345");

            // Aggregates (SUM, MIN, MAX, AVG) on wide DECIMAL.
            let aggs = query_rows(
                eng,
                "SELECT SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM big_ledger",
            );
            assert_eq!(
                fmt_dec(&aggs[0][0]),
                "300000000000000000000000000.1000000001",
                "[{storage:?} {stage}]"
            );
            assert_eq!(
                fmt_dec(&aggs[0][1]),
                "-50000000000000000000000000.0234567890"
            );
            assert_eq!(
                fmt_dec(&aggs[0][2]),
                "250000000000000000000000000.0000000000"
            );
            assert_eq!(
                fmt_dec(&aggs[0][3]),
                "75000000000000000000000000.0250000000",
                "[{storage:?} {stage}]"
            );
        };

        verify(&engine, "live");
        engine.maintain_storage();
        verify(&engine, "flushed");

        // WAL reopen (without checkpoint).
        drop(engine);
        let reopened_wal = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        verify(&reopened_wal, "wal-reopen");

        // Checkpoint + reopen.
        reopened_wal.checkpoint_flushing().unwrap();
        drop(reopened_wal);
        let reopened_ckpt = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        verify(&reopened_ckpt, "ckpt-reopen");
    }

    // GROUP BY on wide DECIMAL containing both small i64-fitting and large 128-bit values,
    // plus order-independent SUM/AVG on DECIMAL(38, 0) where intermediate partial sums exceed
    // i128::MAX before cancelling back within 38 digits.
    let agg_eng = Engine::create(Arc::new(SimVfs::new(42)), EngineConfig::default()).unwrap();
    execute_sql(
        &agg_eng,
        "CREATE TABLE wide_grp (id BIGINT PRIMARY KEY, k DECIMAL(25, 5), v DECIMAL(38, 0))",
    )
    .unwrap();
    execute_sql(
        &agg_eng,
        "INSERT INTO wide_grp VALUES \
            (1, 0.00001, 90000000000000000000000000000000000000), \
            (2, 0.00001, 90000000000000000000000000000000000000), \
            (3, 0.00001, -90000000000000000000000000000000000000), \
            (4, 12345678901234567890.12345, 50000000000000000000000000000000000000), \
            (5, 12345678901234567890.12345, -10000000000000000000000000000000000000)",
    )
    .unwrap();
    let grouped = query_rows(
        &agg_eng,
        "SELECT k, COUNT(*), SUM(v) FROM wide_grp GROUP BY k ORDER BY k ASC",
    );
    assert_eq!(grouped.len(), 2);
    assert_eq!(fmt_dec(&grouped[0][0]), "0.00001");
    assert_eq!(grouped[0][1], Value::Int64(3));
    assert_eq!(
        fmt_dec(&grouped[0][2]),
        "90000000000000000000000000000000000000"
    );
    assert_eq!(fmt_dec(&grouped[1][0]), "12345678901234567890.12345");
    assert_eq!(grouped[1][1], Value::Int64(2));
    assert_eq!(
        fmt_dec(&grouped[1][2]),
        "40000000000000000000000000000000000000"
    );
}

#[test]
fn type_bounds_enforced_across_dml_ddl_truncate_and_reopen() {
    use rizzdb_txn::RowStorage;

    for (idx, storage) in [RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(6200 + idx as u64));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        // Invalid type lengths and out-of-range defaults fail at CREATE TABLE time.
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad1 (id INT PRIMARY KEY, s VARCHAR(0))"
            ),
            Err(Error::InvalidParameterValue { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "CREATE TABLE bad2 (id INT PRIMARY KEY, s CHAR(0))"),
            Err(Error::InvalidParameterValue { .. })
        ));
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad3 (id INT PRIMARY KEY, s SMALLINT DEFAULT 40000)"
            ),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(
                &engine,
                "CREATE TABLE bad4 (id INT PRIMARY KEY, s VARCHAR(3) DEFAULT 'abcd')"
            ),
            Err(Error::StringDataRightTruncation { .. })
        ));

        execute_sql(
            &engine,
            "CREATE TABLE tb (
                id SMALLINT PRIMARY KEY,
                n INT DEFAULT 42,
                vc VARCHAR(5) DEFAULT 'abc',
                ch CHAR(3) DEFAULT 'x'
            )",
        )
        .unwrap();

        // Valid boundaries, trailing ASCII space trimming, and CHAR(3) blank-padding.
        execute_sql(
            &engine,
            "INSERT INTO tb (id, n, vc, ch) VALUES
                (-32768, -2147483648, 'hello   ', 'a'),
                (32767, 2147483647, 'ééééé', 'ab   ')",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO tb (id) VALUES (1)").unwrap();

        assert_eq!(
            query_rows(&engine, "SELECT id, n, vc, ch FROM tb ORDER BY id"),
            vec![
                vec![
                    Value::Int16(-32768),
                    Value::Int32(-2_147_483_648),
                    Value::text("hello"),
                    Value::text("a  "),
                ],
                vec![
                    Value::Int16(1),
                    Value::Int32(42),
                    Value::text("abc"),
                    Value::text("x  "),
                ],
                vec![
                    Value::Int16(32767),
                    Value::Int32(2_147_483_647),
                    Value::text("ééééé"),
                    Value::text("ab "),
                ],
            ]
        );

        // Out-of-range / too-long INSERTs fail cleanly.
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id) VALUES (32768)"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id) VALUES (-32769)"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id, n) VALUES (2, 2147483648)"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id, n) VALUES (2, -2147483649)"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id, vc) VALUES (2, 'abcdef')"),
            Err(Error::StringDataRightTruncation { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id, vc) VALUES (2, 'éééééé')"),
            Err(Error::StringDataRightTruncation { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO tb (id, ch) VALUES (2, 'abcd')"),
            Err(Error::StringDataRightTruncation { .. })
        ));

        // UPDATE enforces bounds and pads CHAR(3).
        assert!(matches!(
            execute_sql(&engine, "UPDATE tb SET n = 3000000000 WHERE id = 1"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "UPDATE tb SET vc = 'toolong' WHERE id = 1"),
            Err(Error::StringDataRightTruncation { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "UPDATE tb SET ch = 'toolong' WHERE id = 1"),
            Err(Error::StringDataRightTruncation { .. })
        ));
        execute_sql(&engine, "UPDATE tb SET ch = 'z' WHERE id = 1").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT ch FROM tb WHERE id = 1"),
            vec![vec![Value::text("z  ")]]
        );

        // Explicit CAST truncates VARCHAR/CHAR, pads CHAR, and checks SMALLINT/INT range.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT 'abcdef'::varchar(3), 'a'::char(4), 'abcdef'::char(4), 32767::smallint"
            ),
            vec![vec![
                Value::text("abc"),
                Value::text("a   "),
                Value::text("abcd"),
                Value::Int16(32767),
            ]]
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT 40000::smallint"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "SELECT 3000000000::int"),
            Err(Error::NumericOverflow)
        ));

        // ALTER TABLE ADD COLUMN with bounds rejects bad defaults and enforces bounds.
        assert!(matches!(
            execute_sql(
                &engine,
                "ALTER TABLE tb ADD COLUMN bad SMALLINT DEFAULT 40000"
            ),
            Err(Error::NumericOverflow)
        ));
        execute_sql(&engine, "ALTER TABLE tb ADD COLUMN tag CHAR(2) DEFAULT 'q'").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT tag FROM tb WHERE id = 1"),
            vec![vec![Value::text("q ")]]
        );
        assert!(matches!(
            execute_sql(&engine, "UPDATE tb SET tag = 'xyz' WHERE id = 1"),
            Err(Error::StringDataRightTruncation { .. })
        ));

        // information_schema.columns reflects declared SQL types & character_maximum_length.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT column_name, data_type, character_maximum_length, numeric_precision
                 FROM information_schema.columns
                 WHERE table_name = 'tb'
                 ORDER BY ordinal_position"
            ),
            vec![
                vec![
                    Value::text("id"),
                    Value::text("smallint"),
                    Value::Null,
                    Value::Int64(16),
                ],
                vec![
                    Value::text("n"),
                    Value::text("integer"),
                    Value::Null,
                    Value::Int64(32),
                ],
                vec![
                    Value::text("vc"),
                    Value::text("character varying"),
                    Value::Int64(5),
                    Value::Null,
                ],
                vec![
                    Value::text("ch"),
                    Value::text("character"),
                    Value::Int64(3),
                    Value::Null,
                ],
                vec![
                    Value::text("tag"),
                    Value::text("character"),
                    Value::Int64(2),
                    Value::Null,
                ],
            ]
        );

        let verify_bounds = |eng: &Engine, stage: &str| {
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO tb (id) VALUES (32768)"),
                    Err(Error::NumericOverflow)
                ),
                "[{storage:?} {stage}] SMALLINT bound lost"
            );
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO tb (id, n) VALUES (9, 3000000000)"),
                    Err(Error::NumericOverflow)
                ),
                "[{storage:?} {stage}] INT bound lost"
            );
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO tb (id, vc) VALUES (9, 'abcdef')"),
                    Err(Error::StringDataRightTruncation { .. })
                ),
                "[{storage:?} {stage}] VARCHAR bound lost"
            );
            assert!(
                matches!(
                    execute_sql(eng, "INSERT INTO tb (id, tag) VALUES (9, 'xyz')"),
                    Err(Error::StringDataRightTruncation { .. })
                ),
                "[{storage:?} {stage}] ALTER ADD COLUMN CHAR bound lost"
            );
        };

        // Bounds survive WAL reopen, checkpoint reopen, and TRUNCATE + reopen.
        drop(engine);
        let wal_reopen = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        verify_bounds(&wal_reopen, "wal-reopen");

        wal_reopen.checkpoint_flushing().unwrap();
        drop(wal_reopen);
        let ckpt_reopen = Engine::open(Arc::clone(&vfs), cfg.clone()).unwrap();
        verify_bounds(&ckpt_reopen, "ckpt-reopen");

        execute_sql(&ckpt_reopen, "TRUNCATE TABLE tb").unwrap();
        verify_bounds(&ckpt_reopen, "post-truncate");
        drop(ckpt_reopen);
        let trunc_reopen = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        verify_bounds(&trunc_reopen, "post-truncate-reopen");
    }
}

#[test]
fn identifier_case_folding_matches_postgresql() {
    let vfs = Arc::new(SimVfs::new(6210));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // Unquoted identifiers fold to lowercase across DDL, DML, indexes, and aliases.
    execute_sql(
        &engine,
        "CREATE TABLE Foo (ID INT PRIMARY KEY, Val TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO FOO (id, VAL) VALUES (1, 'one')").unwrap();
    execute_sql(&engine, "INSERT INTO foo (ID, val) VALUES (2, 'two')").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, val FROM Foo ORDER BY ID"),
        vec![
            vec![Value::Int32(1), Value::text("one")],
            vec![Value::Int32(2), Value::text("two")],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT F.ID, f.VAL FROM FOO AS F ORDER BY f.id"),
        vec![
            vec![Value::Int32(1), Value::text("one")],
            vec![Value::Int32(2), Value::text("two")],
        ]
    );

    // Double-quoted uppercase identifiers do NOT match folded lowercase catalog names.
    assert!(matches!(
        execute_sql(&engine, r#"SELECT * FROM "Foo""#),
        Err(Error::UnknownTableName { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, r#"SELECT "ID" FROM foo"#),
        Err(Error::UnknownColumnName { .. })
    ));

    // Double-quoted mixed-case tables and columns preserve exact case and coexist with lowercase.
    execute_sql(
        &engine,
        r#"CREATE TABLE "Mixed" ("Col" INT PRIMARY KEY, col BIGINT, "Val" TEXT)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO "Mixed" ("Col", col, "Val") VALUES (10, 20, 'hi')"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, r#"SELECT "Col", col, COL, "Val" FROM "Mixed""#),
        vec![vec![
            Value::Int32(10),
            Value::Int64(20),
            Value::Int64(20),
            Value::text("hi"),
        ]]
    );
    assert!(matches!(
        execute_sql(&engine, r#"SELECT * FROM mixed"#),
        Err(Error::UnknownTableName { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, r#"SELECT val FROM "Mixed""#),
        Err(Error::UnknownColumnName { .. })
    ));

    // Index names follow the exact same folding rules.
    execute_sql(&engine, "CREATE INDEX Idx_Foo_Val ON Foo (Val)").unwrap();
    assert!(matches!(
        execute_sql(&engine, r#"DROP INDEX "Idx_Foo_Val""#),
        Err(Error::UnknownIndex { .. } | Error::InvalidQuery { .. })
    ));
    execute_sql(&engine, "DROP INDEX idx_foo_val").unwrap();
}

#[test]
fn sql_round2_returning_reconciliation_and_fk_on_update_cascades() {
    let vfs = Arc::new(SimVfs::new(6298));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. Mixed-type RETURNING must return InvalidQuery (no panic) and widen compatible numerics.
    execute_sql(&engine, "CREATE TABLE rt (id BIGINT PRIMARY KEY)").unwrap();
    assert!(
        matches!(
            execute_sql(
                &engine,
                "INSERT INTO rt VALUES (1), (2) RETURNING CASE WHEN id = 1 THEN 1 ELSE 'abc' END"
            ),
            Err(Error::InvalidQuery { .. } | Error::InvalidValue { .. })
        ),
        "a string literal that is not an integer must fail like a cast instead of panicking"
    );
    let widened = execute_sql(
        &engine,
        "INSERT INTO rt VALUES (1), (2) RETURNING CASE WHEN id = 1 THEN 1 ELSE 2.5 END",
    )
    .unwrap();
    let SqlResult::Query(rs) = widened else {
        panic!("expected query result");
    };
    assert_eq!(
        rs.to_rows(),
        vec![
            vec![Value::Decimal(rizzdb_core::Decimal::new(10, 1).unwrap())],
            vec![Value::Decimal(rizzdb_core::Decimal::new(25, 1).unwrap())],
        ]
    );

    // 2. Multi-row FK key shift (`1 -> 3, 2 -> 1`) must cascade all children cleanly.
    execute_sql(
        &engine,
        "CREATE TABLE p_cas (pk BIGINT PRIMARY KEY, k BIGINT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_cas (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p_cas(k) ON UPDATE CASCADE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_cas VALUES (1, 1), (2, 2)").unwrap();
    execute_sql(&engine, "INSERT INTO c_cas VALUES (10, 1), (20, 2)").unwrap();
    execute_sql(
        &engine,
        "UPDATE p_cas SET k = CASE WHEN k = 1 THEN 3 WHEN k = 2 THEN 1 END",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, pid FROM c_cas ORDER BY id"),
        vec![
            vec![Value::Int64(10), Value::Int64(3)],
            vec![Value::Int64(20), Value::Int64(1)],
        ]
    );

    // ON UPDATE RESTRICT must reject a key shift touching a referenced key; NO ACTION allows a
    // shift where the old key (`1`) is still owned by a surviving parent row at statement end.
    execute_sql(
        &engine,
        "CREATE TABLE p_res (pk BIGINT PRIMARY KEY, k BIGINT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_res (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p_res(k) ON UPDATE RESTRICT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_res VALUES (1, 1), (2, 2)").unwrap();
    execute_sql(&engine, "INSERT INTO c_res VALUES (10, 1)").unwrap();
    assert!(
        matches!(
            execute_sql(
                &engine,
                "UPDATE p_res SET k = CASE WHEN k = 1 THEN 3 WHEN k = 2 THEN 1 END"
            ),
            Err(Error::RestrictViolation(_))
        ),
        "RESTRICT must reject multi-row shift of referenced key 1"
    );

    execute_sql(
        &engine,
        "CREATE TABLE p_na (pk BIGINT PRIMARY KEY, k BIGINT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_na (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p_na(k) ON UPDATE NO ACTION)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_na VALUES (1, 1), (2, 2)").unwrap();
    execute_sql(&engine, "INSERT INTO c_na VALUES (10, 1)").unwrap();
    execute_sql(
        &engine,
        "UPDATE p_na SET k = CASE WHEN k = 1 THEN 3 WHEN k = 2 THEN 1 END",
    )
    .unwrap();

    // 3. FK ON UPDATE CASCADE must enforce child SMALLINT and VARCHAR(n) bounds.
    execute_sql(
        &engine,
        "CREATE TABLE p_big (pk INT PRIMARY KEY, k BIGINT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_small (id INT PRIMARY KEY, pid SMALLINT REFERENCES p_big(k) ON UPDATE CASCADE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_big VALUES (1, 1)").unwrap();
    execute_sql(&engine, "INSERT INTO c_small VALUES (1, 1)").unwrap();
    assert!(
        matches!(
            execute_sql(&engine, "UPDATE p_big SET k = 40000 WHERE pk = 1"),
            Err(Error::NumericOverflow)
        ),
        "CASCADE into SMALLINT child must reject overflow"
    );

    execute_sql(
        &engine,
        "CREATE TABLE p_txt (pk INT PRIMARY KEY, code TEXT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_vc (id INT PRIMARY KEY, pcode VARCHAR(3) REFERENCES p_txt(code) ON UPDATE CASCADE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_txt VALUES (1, 'ab')").unwrap();
    execute_sql(&engine, "INSERT INTO c_vc VALUES (1, 'ab')").unwrap();
    assert!(
        matches!(
            execute_sql(&engine, "UPDATE p_txt SET code = 'abcdef' WHERE pk = 1"),
            Err(Error::StringDataRightTruncation { .. })
        ),
        "CASCADE into VARCHAR(3) child must reject truncation"
    );

    // 4. Two sibling FKs on the same child table referencing the same parent must cascade and
    //    SET NULL together without spuriously failing mid-cascade.
    execute_sql(
        &engine,
        "CREATE TABLE p_sib (pk BIGINT PRIMARY KEY, k BIGINT UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c_sib ( \
             id BIGINT PRIMARY KEY, \
             p1 BIGINT REFERENCES p_sib(k) ON UPDATE CASCADE ON DELETE SET NULL, \
             p2 BIGINT REFERENCES p_sib(k) ON UPDATE CASCADE ON DELETE SET NULL \
         )",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p_sib VALUES (1, 1)").unwrap();
    execute_sql(&engine, "INSERT INTO c_sib VALUES (10, 1, 1)").unwrap();
    execute_sql(&engine, "UPDATE p_sib SET k = 2 WHERE pk = 1").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, p1, p2 FROM c_sib"),
        vec![vec![Value::Int64(10), Value::Int64(2), Value::Int64(2)]]
    );
    execute_sql(&engine, "DELETE FROM p_sib WHERE pk = 1").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, p1, p2 FROM c_sib"),
        vec![vec![Value::Int64(10), Value::Null, Value::Null]]
    );

    // 5. Self-referencing ON UPDATE CASCADE on a row pointing to itself must succeed.
    execute_sql(
        &engine,
        "CREATE TABLE emp (pk BIGINT PRIMARY KEY, code BIGINT UNIQUE, mgr BIGINT REFERENCES emp(code) ON UPDATE CASCADE)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO emp VALUES (1, 1, 1), (2, 2, 1)").unwrap();
    execute_sql(&engine, "UPDATE emp SET code = 10 WHERE pk = 1").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT pk, code, mgr FROM emp ORDER BY pk"),
        vec![
            vec![Value::Int64(1), Value::Int64(10), Value::Int64(10)],
            vec![Value::Int64(2), Value::Int64(2), Value::Int64(10)],
        ]
    );
}

#[test]
fn dml_expressions_bind_and_coerce_like_select() {
    let vfs = Arc::new(SimVfs::new(6311));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    // The same `CASE` branch coercion as `SELECT`: `1` widens to the `1.5` branch's decimal, so
    // each expression divides decimals (`0.5`), never integers (`0`).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT CASE WHEN true THEN 1 ELSE 1.5 END / 2 = 0.5"
        ),
        vec![vec![Value::Bool(true)]]
    );
    execute_sql(
        &engine,
        "CREATE TABLE dc (
            id BIGINT PRIMARY KEY,
            d DECIMAL(10, 2) DEFAULT (CASE WHEN true THEN 1 ELSE 1.5 END / 2),
            CHECK (CASE WHEN id > 0 THEN 1 ELSE 1.5 END / 2 > 0)
        )",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO dc (id) VALUES (1)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO dc VALUES (2, CASE WHEN true THEN 1 ELSE 1.5 END / 2), (3, 0)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "UPDATE dc SET d = CASE WHEN id > 0 THEN 1 ELSE 1.5 END / 2 WHERE id = 3",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO dc VALUES (4, 0) ON CONFLICT (id) DO UPDATE \
         SET d = CASE WHEN excluded.id > 0 THEN 1 ELSE 1.5 END / 2",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO dc VALUES (4, 9) ON CONFLICT (id) DO UPDATE \
         SET d = CASE WHEN excluded.id > 0 THEN 1 ELSE 1.5 END / 2 \
         WHERE CASE WHEN dc.d > 0 THEN 1 ELSE 1.5 END / 2 < 1",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, d = 0.5 FROM dc ORDER BY id"),
        (1..=4)
            .map(|i| vec![Value::Int64(i), Value::Bool(true)])
            .collect::<Vec<_>>()
    );
    assert_eq!(
        query_rows(
            &engine,
            "UPDATE dc SET d = d WHERE id = 1 RETURNING CASE WHEN id > 0 THEN 1 ELSE 1.5 END / 2 = 0.5"
        ),
        vec![vec![Value::Bool(true)]]
    );
    // Errors keep their wording.
    for (sql, needle) in [
        ("INSERT INTO dc VALUES (9, id)", "not allowed"),
        ("UPDATE dc SET d = other.d", "does not match target table"),
        ("UPDATE dc SET d = nosuch", "nosuch"),
        (
            "INSERT INTO dc VALUES (1, 0) ON CONFLICT (id) DO UPDATE SET d = other.d",
            "or EXCLUDED",
        ),
    ] {
        let err = execute_sql(&engine, sql).unwrap_err().to_string();
        assert!(err.contains(needle), "{sql}: {err}");
    }
}

/// Every DML clause names columns by the binder's rule: a qualified target column, the
/// `EXCLUDED` row, a key equality written `table.key`, and the clause restrictions.
#[test]
fn dml_clauses_name_columns_as_the_binder_does() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x51d3)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE rb (id BIGINT PRIMARY KEY, v BIGINT CHECK (rb.v > 0))",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "INSERT INTO rb VALUES (1, 2) RETURNING rb.id, v * 2"
        ),
        vec![vec![Value::Int64(1), Value::Int64(4)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "UPDATE rb SET v = rb.v + 1 WHERE rb.id = 1 RETURNING rb.*"
        ),
        vec![vec![Value::Int64(1), Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "INSERT INTO rb VALUES (1, 10) ON CONFLICT (id) DO UPDATE \
             SET v = excluded.v + rb.v WHERE rb.v < 100 RETURNING v"
        ),
        vec![vec![Value::Int64(13)]]
    );
    assert_eq!(
        query_rows(&engine, "DELETE FROM rb WHERE rb.id = 1 RETURNING id"),
        vec![vec![Value::Int64(1)]]
    );
    // A CHECK that reads a column keeps it from being dropped.
    let err = execute_sql(&engine, "ALTER TABLE rb DROP COLUMN v")
        .unwrap_err()
        .to_string();
    assert!(err.contains("CHECK constraint depends on it"), "{err}");
    for (sql, needle) in [
        (
            "CREATE TABLE rb2 (a BIGINT CHECK ((SELECT 1) > 0))",
            "subqueries are not allowed in CHECK constraint",
        ),
        (
            "CREATE TABLE rb2 (a BIGINT DEFAULT (SELECT 1))",
            "subqueries are not allowed in DEFAULT expression",
        ),
        (
            "INSERT INTO rb VALUES (2, 1) RETURNING other.id",
            "does not match target table \"rb\" in RETURNING",
        ),
        (
            "INSERT INTO rb VALUES (2, 1) RETURNING other.*",
            "does not match target table \"rb\" in RETURNING",
        ),
        (
            "INSERT INTO rb VALUES (2, 1) RETURNING count(*)",
            "aggregate functions are not allowed in RETURNING",
        ),
        (
            "CREATE TABLE rb2 (a BIGINT DEFAULT (a + 1))",
            "is not allowed in DEFAULT expression",
        ),
        (
            "CREATE TABLE rb2 (a BIGINT CHECK (other.a > 0))",
            "does not match target table \"rb2\" in CHECK constraint",
        ),
    ] {
        let err = execute_sql(&engine, sql).unwrap_err().to_string();
        assert!(err.contains(needle), "{sql}: {err}");
    }
}

/// A `$n` takes the common type of the values beside it in `COALESCE`/`CASE`/`NULLIF`/`GREATEST`,
/// and a `$n` nothing types is `text` in the description, as the server then sends it.
#[test]
fn untyped_parameters_are_described_as_they_run() {
    use rizzdb_core::DataType::{Int64, Text};
    let engine = Engine::create(Arc::new(SimVfs::new(0x7a3e)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE up (id BIGINT PRIMARY KEY, a BIGINT, s TEXT)",
    )
    .unwrap();
    for (sql, params, cols) in [
        ("SELECT $1", vec![Text], vec![Text]),
        ("SELECT $1 FROM up GROUP BY 1", vec![Text], vec![Text]),
        ("SELECT (SELECT $1)", vec![Text], vec![Text]),
        ("SELECT COALESCE($1, a) FROM up", vec![Int64], vec![Int64]),
        ("SELECT COALESCE(a, $1) FROM up", vec![Int64], vec![Int64]),
        (
            "SELECT NULLIF(a, $1), GREATEST(id, $2) FROM up",
            vec![Int64, Int64],
            vec![Int64, Int64],
        ),
        (
            "SELECT CASE WHEN id > 0 THEN $1 ELSE a END FROM up",
            vec![Int64],
            vec![Int64],
        ),
        (
            "SELECT CASE WHEN id > 0 THEN $1 END FROM up",
            vec![Text],
            vec![Text],
        ),
    ] {
        let desc = prepare_sql(sql)
            .unwrap()
            .describe(&engine.begin_read_only())
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let params: Vec<_> = params.into_iter().map(Some).collect();
        assert_eq!(desc.param_types, params, "{sql}");
        let got: Vec<_> = desc.columns.unwrap().into_iter().map(|(_, t)| t).collect();
        assert_eq!(got, cols, "{sql}");
    }
}

/// A transaction that drops a table (`TRUNCATE` replaces it, `DROP TABLE` removes it) fails to
/// commit when another transaction committed rows to that table after its snapshot, instead of
/// discarding them (first committer wins); with no such commit it succeeds.
#[test]
fn dropping_a_table_written_after_the_snapshot_conflicts() {
    for (storage, ddl) in [
        ("", "TRUNCATE tl"),
        (" WITH (storage = column)", "TRUNCATE tl"),
        ("", "DROP TABLE tl"),
    ] {
        let engine = Engine::create(Arc::new(SimVfs::new(9301)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE tl (id BIGINT PRIMARY KEY, v TEXT){storage}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE tl_archive (id BIGINT PRIMARY KEY, v TEXT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO tl VALUES (1, 'old')").unwrap();

        let mut t = engine.begin();
        execute_sql_in_txn(&mut t, "INSERT INTO tl_archive SELECT * FROM tl").unwrap();
        execute_sql_in_txn(&mut t, ddl).unwrap();
        // Committed and acknowledged after `t`'s snapshot.
        execute_sql(&engine, "INSERT INTO tl VALUES (2, 'new')").unwrap();
        let err = t.commit().unwrap_err();
        assert!(
            matches!(err, Error::WriteConflict { .. }),
            "{ddl}{storage}: {err}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT id FROM tl ORDER BY id"),
            vec![vec![Value::Int64(1)], vec![Value::Int64(2)]],
            "{ddl}{storage}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT count(*) FROM tl_archive"),
            vec![vec![Value::Int64(0)]]
        );

        // Without a concurrent commit the same transaction commits.
        let mut t = engine.begin();
        execute_sql_in_txn(&mut t, "INSERT INTO tl_archive SELECT * FROM tl").unwrap();
        execute_sql_in_txn(&mut t, ddl).unwrap();
        t.commit().unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT count(*) FROM tl_archive"),
            vec![vec![Value::Int64(2)]]
        );
    }
}

#[test]
fn catalog_oid_columns_take_quoted_integers_and_catalog_functions_read_the_snapshot() {
    let engine = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).expect("engine");
    execute_sql(
        &engine,
        "CREATE TABLE oid_t (id BIGINT PRIMARY KEY, n BIGINT)",
    )
    .expect("create");
    let oid = match query_rows(
        &engine,
        "SELECT oid FROM pg_catalog.pg_class WHERE relname = 'oid_t'",
    )
    .as_slice()
    {
        [row] => row[0].clone(),
        other => panic!("one pg_class row expected, got {other:?}"),
    };
    let Value::Int64(oid) = oid else {
        panic!("an integer oid expected, got {oid:?}");
    };
    // A quoted integer compared with an object-identifier column reads as an oid, on either
    // side and through a join.
    for sql in [
        format!("SELECT relname FROM pg_catalog.pg_class WHERE oid = '{oid}'"),
        format!("SELECT relname FROM pg_catalog.pg_class WHERE '{oid}' = oid"),
        format!(
            "SELECT c.relname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
             WHERE a.attrelid = '{oid}' AND a.attname = 'n'"
        ),
    ] {
        assert_eq!(
            query_rows(&engine, &sql),
            vec![vec![Value::text("oid_t")]],
            "{sql}"
        );
    }
    // Catalog functions read the statement's catalog.
    assert_eq!(
        query_rows(
            &engine,
            &format!(
                "SELECT pg_get_constraintdef(oid) FROM pg_catalog.pg_constraint \
                 WHERE conrelid = '{oid}'"
            ),
        ),
        vec![vec![Value::text("PRIMARY KEY (id)")]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT to_regclass('oid_t')"),
        vec![vec![Value::Int64(oid)]]
    );
    // Untyped string literals coerce against user integer columns too (`'5'` -> `5`, `'x'` -> 22P02),
    // while explicit `::text` keeps strict typing.
    execute_sql(&engine, "INSERT INTO oid_t VALUES (1, 5)").expect("insert");
    assert_eq!(
        query_rows(&engine, "SELECT id FROM oid_t WHERE n = '5'"),
        vec![vec![Value::Int64(1)]]
    );
    assert!(matches!(
        execute_sql(&engine, "SELECT id FROM oid_t WHERE n = 'x'"),
        Err(Error::InvalidValue { .. })
    ));
    assert!(
        execute_sql(&engine, "SELECT id FROM oid_t WHERE n = '5'::text").is_err(),
        "an explicitly typed text value against an integer column must not coerce"
    );
}

#[test]
fn writes_that_differ_only_in_literals_read_each_literal_as_its_own_statement_would() {
    let engine = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).expect("engine");
    execute_sql(
        &engine,
        "CREATE TABLE lit_t (id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE, s TEXT, b BOOL, v VARCHAR(3))",
    )
    .expect("create");
    for i in 1..=6 {
        execute_sql(
            &engine,
            &format!("INSERT INTO lit_t VALUES ({i}, {i}, {i}.5, 's{i}', true, 'v')"),
        )
        .expect("insert");
    }
    // The same shapes with other literals: each statement reads its own values.
    for (id, n) in [(1, 10), (2, 20), (3, 30)] {
        execute_sql(
            &engine,
            &format!("UPDATE lit_t SET n = {n}, s = 'x{n}' WHERE id = {id}"),
        )
        .expect("update");
    }
    for (lo, hi) in [(5, 5), (6, 6)] {
        execute_sql(
            &engine,
            &format!("DELETE FROM lit_t WHERE id BETWEEN {lo} AND {hi}"),
        )
        .expect("delete");
    }
    assert_eq!(
        query_rows(&engine, "SELECT id, n, s FROM lit_t ORDER BY id"),
        vec![
            vec![Value::Int64(1), Value::Int64(10), Value::text("x10")],
            vec![Value::Int64(2), Value::Int64(20), Value::text("x20")],
            vec![Value::Int64(3), Value::Int64(30), Value::text("x30")],
            vec![Value::Int64(4), Value::Int64(4), Value::text("s4")],
        ]
    );
    // Literals of another type than their column: an integer into a float column, a float
    // column compared with an integer, a quoted integer assigned to or compared with an integer
    // column (explicit `::text` comparison stays an error), then a flag.
    execute_sql(&engine, "UPDATE lit_t SET f = 7 WHERE f > 3").expect("int into float");
    execute_sql(&engine, "UPDATE lit_t SET n = '40' WHERE id = '4'").expect("quoted int");
    assert!(execute_sql(&engine, "UPDATE lit_t SET n = 41 WHERE id = '4'::text").is_err());
    execute_sql(
        &engine,
        "UPDATE lit_t SET b = false WHERE n = 40 AND b = true",
    )
    .expect("bool");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, n, f, b FROM lit_t WHERE id >= 3 ORDER BY id"
        ),
        vec![
            vec![
                Value::Int64(3),
                Value::Int64(30),
                Value::float(7.0),
                Value::Bool(true)
            ],
            vec![
                Value::Int64(4),
                Value::Int64(40),
                Value::float(7.0),
                Value::Bool(false)
            ],
        ]
    );
    // The errors a literal raises stay the statement's: a text that is no integer, a text
    // longer than its column, and the shape run again with a value that fits.
    assert!(execute_sql(&engine, "UPDATE lit_t SET n = 'abc' WHERE id = 1").is_err());
    assert!(execute_sql(&engine, "UPDATE lit_t SET v = 'long' WHERE id = 1").is_err());
    execute_sql(&engine, "UPDATE lit_t SET v = 'ok' WHERE id = 1").expect("fits");
    assert_eq!(
        query_rows(&engine, "SELECT v FROM lit_t WHERE id = 1"),
        vec![vec![Value::text("ok")]]
    );
}

/// Subqueries work in `INSERT ... VALUES`, `UPDATE ... SET`, `ON CONFLICT DO UPDATE`,
/// and `RETURNING`, reading the pre-statement snapshot for multi-row writes.
#[test]
fn dml_subqueries_in_values_set_conflict_and_returning() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5b0a)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE dml_ref (k BIGINT PRIMARY KEY, bonus BIGINT, tag TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE dml_t (id BIGINT PRIMARY KEY, val BIGINT, note TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO dml_ref VALUES (1, 100, 'alpha'), (2, 200, 'beta')",
    )
    .unwrap();

    // Uncorrelated scalar subqueries in INSERT ... VALUES, empty -> NULL, and multi-row snapshot.
    assert_eq!(
        query_rows(
            &engine,
            "INSERT INTO dml_t VALUES \
             (1, (SELECT MAX(bonus) FROM dml_ref), (SELECT tag FROM dml_ref WHERE k = 1)), \
             (2, (SELECT bonus FROM dml_ref WHERE k = 99), (SELECT COALESCE(MAX(note), 'init') FROM dml_t)) \
             RETURNING id, val, note, (SELECT tag FROM dml_ref WHERE k = dml_t.id) AS ref_tag"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(200),
                Value::text("alpha"),
                Value::text("alpha"),
            ],
            vec![
                Value::Int64(2),
                Value::Null,
                Value::text("init"),
                Value::text("beta"),
            ],
        ]
    );

    // Correlated and self-referencing subqueries in UPDATE SET and RETURNING.
    // Self-referencing MAX(val) must observe the pre-statement snapshot (200) for every row.
    assert_eq!(
        query_rows(
            &engine,
            "UPDATE dml_t SET \
               val = COALESCE(val, 0) + (SELECT bonus FROM dml_ref WHERE k = dml_t.id), \
               note = (SELECT MAX(val)::text FROM dml_t) \
             RETURNING id, val, note, (SELECT tag FROM dml_ref WHERE k = dml_t.id) AS ref_tag"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(300),
                Value::text("200"),
                Value::text("alpha"),
            ],
            vec![
                Value::Int64(2),
                Value::Int64(200),
                Value::text("200"),
                Value::text("beta"),
            ],
        ]
    );

    // Correlated subquery in ON CONFLICT DO UPDATE SET and WHERE.
    assert_eq!(
        query_rows(
            &engine,
            "INSERT INTO dml_t VALUES (1, 5, 'up'), (2, 5, 'up') \
             ON CONFLICT (id) DO UPDATE \
               SET val = dml_t.val + excluded.val + (SELECT bonus FROM dml_ref WHERE k = dml_t.id) \
               WHERE EXISTS (SELECT 1 FROM dml_ref WHERE k = dml_t.id AND bonus >= 200) \
             RETURNING id, val"
        ),
        vec![vec![Value::Int64(2), Value::Int64(405)]]
    );

    // Correlated subquery in DELETE ... RETURNING.
    assert_eq!(
        query_rows(
            &engine,
            "DELETE FROM dml_t WHERE id = 1 \
             RETURNING id, (SELECT tag FROM dml_ref WHERE k = dml_t.id)"
        ),
        vec![vec![Value::Int64(1), Value::text("alpha")]]
    );

    // Scalar subquery returning >1 row fails atomically with cardinality error (21000).
    let err = execute_sql(
        &engine,
        "UPDATE dml_t SET val = (SELECT bonus FROM dml_ref)",
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.to_lowercase().contains("more than one row"),
        "expected cardinality error, got: {err}"
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, val FROM dml_t ORDER BY id"),
        vec![vec![Value::Int64(2), Value::Int64(405)]]
    );

    // Extended-protocol Describe handles parameter inference and output typing inside DML subqueries.
    let desc = prepare_sql(
        "UPDATE dml_t SET val = (SELECT bonus FROM dml_ref WHERE k = $1) \
         RETURNING id, (SELECT tag FROM dml_ref WHERE k = dml_t.id)",
    )
    .unwrap()
    .describe(&engine.begin_read_only())
    .unwrap();
    assert_eq!(desc.param_types, vec![Some(rizzdb_core::DataType::Int64)]);
    let cols: Vec<_> = desc.columns.unwrap().into_iter().map(|(_, t)| t).collect();
    assert_eq!(
        cols,
        vec![rizzdb_core::DataType::Int64, rizzdb_core::DataType::Text]
    );
}

/// Pin intentional dialect differences documented in ADR-0058 (`DIFF-05`, `DIFF-16`, `DIFF-24`)
/// and the current `ARRAY(SELECT ...)` text representation (`DIFF-08`, tracked for native arrays).
#[test]
fn pg_compat_keep_assignment_limit_negzero_and_array_subquery() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5b0b)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE k_t (id INT PRIMARY KEY, n INT, s TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO k_t VALUES (1, 10, 'a'), (2, 20, 'b')").unwrap();

    // DIFF-05 (keep): -0.0::float8 canonicalizes to 0.
    let rows = query_rows(&engine, "SELECT (-0.0::float8)::text");
    assert_eq!(rows, vec![vec![Value::text("0")]]);

    // DIFF-16 (keep): fractional LIMIT is rejected instead of rounded.
    assert!(execute_sql(&engine, "SELECT id FROM k_t LIMIT 1.5").is_err());

    // DIFF-24 (keep): lossy float/decimal-to-int and int-to-text assignment casts are rejected.
    assert!(execute_sql(&engine, "INSERT INTO k_t VALUES (3, 1.5, 'c')").is_err());
    assert!(execute_sql(&engine, "INSERT INTO k_t VALUES (3, 30, 123)").is_err());
    assert!(execute_sql(&engine, "UPDATE k_t SET n = 1.5 WHERE id = 1").is_err());
    assert!(execute_sql(&engine, "UPDATE k_t SET s = 123 WHERE id = 1").is_err());

    // DIFF-08 (closed): ARRAY(SELECT int_col) returns typed DataType::Array(Int32).
    let desc = prepare_sql("SELECT ARRAY(SELECT n FROM k_t ORDER BY id)")
        .unwrap()
        .describe(&engine.begin_read_only())
        .unwrap();
    let cols: Vec<_> = desc.columns.unwrap().into_iter().map(|(_, t)| t).collect();
    assert_eq!(
        cols,
        vec![rizzdb_core::DataType::Array(
            rizzdb_core::ArrayElemType::Int32
        )]
    );
    assert_eq!(
        query_rows(&engine, "SELECT ARRAY(SELECT n FROM k_t ORDER BY id)"),
        vec![vec![Value::Array(
            rizzdb_core::ArrayVal::parse_pg_text(rizzdb_core::ArrayElemType::Int32, "{10,20}")
                .unwrap()
        )]]
    );
}

/// Layer-1 JSON dot-path syntax (`j.a`, `j.nested.v`, `k.j.a`) works consistently in
/// `UPDATE ... SET`, `ON CONFLICT DO UPDATE`, `RETURNING`, and `CHECK` as in `SELECT`/`WHERE`.
#[test]
fn json_dot_path_in_update_set_and_returning() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5b0c)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE jk (id BIGINT PRIMARY KEY, a BIGINT, note TEXT, j JSON)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO jk VALUES \
         (1, 0, '', '{\"a\": 42, \"nested\": {\"v\": \"hi\"}}'), \
         (2, 0, '', '{\"a\": 99, \"nested\": {\"v\": \"yo\"}}')",
    )
    .unwrap();

    assert_eq!(
        query_rows(
            &engine,
            "UPDATE jk SET a = j.a::bigint, note = j.nested.v WHERE j.a::bigint >= 42 \
             RETURNING id, a, note, j.a"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Int64(42),
                Value::text("hi"),
                Value::text("42"),
            ],
            vec![
                Value::Int64(2),
                Value::Int64(99),
                Value::text("yo"),
                Value::text("99"),
            ],
        ]
    );

    // Table-qualified and EXCLUDED-qualified JSON dot paths in ON CONFLICT DO UPDATE.
    assert_eq!(
        query_rows(
            &engine,
            "INSERT INTO jk VALUES (1, 0, '', '{\"a\": 7, \"nested\": {\"v\": \"new\"}}') \
             ON CONFLICT (id) DO UPDATE \
               SET a = jk.a + excluded.j.a::bigint, note = excluded.j.nested.v \
             RETURNING id, a, note"
        ),
        vec![vec![Value::Int64(1), Value::Int64(49), Value::text("new")]]
    );

    // Unknown qualifiers that are neither the table nor a JSON column remain rejected.
    let err = execute_sql(&engine, "UPDATE jk SET a = other.a::bigint WHERE id = 1")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("does not match target table \"jk\""),
        "unexpected error: {err}"
    );
}

#[test]
fn persisted_views_survive_wal_replay_and_checkpoint_reopen() {
    let vfs = Arc::new(SimVfs::new(0x51e7));
    {
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE vbase (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, amt BIGINT NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO vbase VALUES (1, 'a', 10), (2, 'b', 25), (3, 'a', 30)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE VIEW v_a AS SELECT id, amt FROM vbase WHERE grp = 'a'",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE VIEW v_sum(g, total) AS SELECT grp, SUM(amt) FROM vbase GROUP BY grp",
        )
        .unwrap();
        execute_sql(&engine, "CREATE VIEW v_drop_me AS SELECT id FROM vbase").unwrap();
        execute_sql(&engine, "DROP VIEW v_drop_me").unwrap();

        // Savepoint rollback inside explicit transaction unwinds view DDL cleanly.
        let mut txn = engine.begin();
        execute_sql_in_txn(
            &mut txn,
            "CREATE OR REPLACE VIEW v_a AS SELECT id, amt, amt * 2 AS dbl FROM vbase WHERE grp = 'a'",
        )
        .unwrap();
        let sp = txn.savepoint();
        execute_sql_in_txn(&mut txn, "CREATE VIEW v_rolled_back AS SELECT 1 AS x").unwrap();
        assert!(
            txn.view(&rizzdb_core::ObjectName::in_public("v_rolled_back"))
                .is_some()
        );
        txn.rollback_to(sp);
        assert!(
            txn.view(&rizzdb_core::ObjectName::in_public("v_rolled_back"))
                .is_none()
        );
        let _ = txn.commit().unwrap();
    }

    // Reopen from WAL only (no checkpoint yet): views and OR REPLACE must survive.
    {
        let engine = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, amt, dbl FROM v_a ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(10), Value::Int64(20)],
                vec![Value::Int64(3), Value::Int64(30), Value::Int64(60)],
            ]
        );
        assert_eq!(
            query_rows(&engine, "SELECT g, total FROM v_sum ORDER BY g"),
            vec![
                vec![Value::text("a"), Value::Int64(40)],
                vec![Value::text("b"), Value::Int64(25)],
            ]
        );
        assert!(execute_sql(&engine, "SELECT * FROM v_drop_me").is_err());
        assert!(execute_sql(&engine, "SELECT * FROM v_rolled_back").is_err());

        // Checkpoint and verify catalog survives checkpoint + reopen.
        execute_sql(&engine, "CHECKPOINT").unwrap();
    }

    {
        let engine = Engine::open(vfs, EngineConfig::default()).unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT viewname FROM pg_catalog.pg_views ORDER BY viewname"
            ),
            vec![vec![Value::text("v_a")], vec![Value::text("v_sum")]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT id, dbl FROM v_a ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(20)],
                vec![Value::Int64(3), Value::Int64(60)],
            ]
        );
    }
}

#[test]
fn multi_engine_plan_cache_and_write_template_isolation_oracle() {
    use rizzdb_query::{Statement, execute_sql_with, prepare_sql};

    let unwrap_rows = |res: SqlResult| match res {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<Vec<Value>>>(),
        other => panic!("expected query result, got {other:?}"),
    };

    // 1. Two simultaneous engines in the same process with IDENTICAL catalog versions but
    //    swapped TableIds and incompatible column schemas for table `t`.
    let e1 = Engine::create(Arc::new(SimVfs::new(9101)), EngineConfig::default()).unwrap();
    let e2 = Engine::create(Arc::new(SimVfs::new(9102)), EngineConfig::default()).unwrap();
    assert_ne!(e1.engine_id(), e2.engine_id());

    // Both engines advance to CatalogVersion(2):
    // - e1: `t` is TableId(0) with (id BIGINT, a TEXT, b BIGINT), `other` is TableId(1).
    // - e2: `other` is TableId(0), `t` is TableId(1) with (id BIGINT, b BIGINT, a TEXT).
    execute_sql(
        &e1,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT, b BIGINT)",
    )
    .unwrap();
    execute_sql(&e1, "CREATE TABLE other (id BIGINT PRIMARY KEY, x TEXT)").unwrap();

    execute_sql(&e2, "CREATE TABLE other (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    execute_sql(
        &e2,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, b BIGINT, a TEXT)",
    )
    .unwrap();
    assert_eq!(e1.catalog_version(), e2.catalog_version());

    // Interleaved INSERT, SELECT, UPDATE (hits write_template), and DELETE across both engines.
    execute_sql(
        &e1,
        "INSERT INTO t (id, a, b) VALUES (1, 'e1_one', 10), (2, 'e1_two', 20)",
    )
    .unwrap();
    execute_sql(
        &e2,
        "INSERT INTO t (id, a, b) VALUES (1, 'e2_one', 100), (2, 'e2_two', 200)",
    )
    .unwrap();

    let sel_sql = "SELECT id, a, b FROM t WHERE id = 1";
    assert_eq!(
        query_rows(&e1, sel_sql),
        vec![vec![
            Value::Int64(1),
            Value::text("e1_one"),
            Value::Int64(10)
        ]]
    );
    assert_eq!(
        query_rows(&e2, sel_sql),
        vec![vec![
            Value::Int64(1),
            Value::text("e2_one"),
            Value::Int64(100)
        ]]
    );

    // Unprepared UPDATE / DELETE with literals exercise WriteShapeCache on identical shapes.
    execute_sql(&e1, "UPDATE t SET b = 11 WHERE id = 1").unwrap();
    execute_sql(&e2, "UPDATE t SET b = 111 WHERE id = 1").unwrap();
    execute_sql(&e1, "DELETE FROM t WHERE id = 2").unwrap();
    execute_sql(&e2, "DELETE FROM t WHERE id = 2").unwrap();

    assert_eq!(
        query_rows(&e1, "SELECT id, a, b FROM t ORDER BY id"),
        vec![vec![
            Value::Int64(1),
            Value::text("e1_one"),
            Value::Int64(11)
        ]]
    );
    assert_eq!(
        query_rows(&e2, "SELECT id, a, b FROM t ORDER BY id"),
        vec![vec![
            Value::Int64(1),
            Value::text("e2_one"),
            Value::Int64(111)
        ]]
    );
    // Ensure e2's TableId(0) (`other`) was never corrupted by e1's TableId(0) (`t`) writes.
    assert!(query_rows(&e2, "SELECT * FROM other").is_empty());

    // 2. A single PreparedSql handle reused across both engines must never hit a cross-engine Memo.
    let prep_sel = prepare_sql("SELECT id, a, b FROM t WHERE id = $1").unwrap();
    let prep_upd = prepare_sql("UPDATE t SET b = $1 WHERE id = $2").unwrap();
    assert_eq!(
        unwrap_rows(prep_sel.execute(&e1, &[Value::Int64(1)]).unwrap()),
        vec![vec![
            Value::Int64(1),
            Value::text("e1_one"),
            Value::Int64(11)
        ]]
    );
    assert_eq!(
        unwrap_rows(prep_sel.execute(&e2, &[Value::Int64(1)]).unwrap()),
        vec![vec![
            Value::Int64(1),
            Value::text("e2_one"),
            Value::Int64(111)
        ]]
    );
    prep_upd
        .execute(&e1, &[Value::Int64(12), Value::Int64(1)])
        .unwrap();
    prep_upd
        .execute(&e2, &[Value::Int64(112), Value::Int64(1)])
        .unwrap();
    assert_eq!(
        query_rows(&e1, "SELECT b FROM t WHERE id = 1"),
        vec![vec![Value::Int64(12)]]
    );
    assert_eq!(
        query_rows(&e2, "SELECT b FROM t WHERE id = 1"),
        vec![vec![Value::Int64(112)]]
    );

    // 3. Drop-and-recreate cycle reusing the exact same seed & CatalogVersion(1) with a new schema.
    let old_id = e1.engine_id();
    drop(e1);
    let e1_recreated =
        Engine::create(Arc::new(SimVfs::new(9101)), EngineConfig::default()).unwrap();
    assert_ne!(e1_recreated.engine_id(), old_id);
    execute_sql(
        &e1_recreated,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, b BIGINT, a TEXT)",
    )
    .unwrap();
    execute_sql(
        &e1_recreated,
        "INSERT INTO t (id, b, a) VALUES (1, 777, 'fresh')",
    )
    .unwrap();
    assert_eq!(
        query_rows(&e1_recreated, sel_sql),
        vec![vec![
            Value::Int64(1),
            Value::text("fresh"),
            Value::Int64(777)
        ]]
    );
    execute_sql(&e1_recreated, "UPDATE t SET b = 778 WHERE id = 1").unwrap();
    assert_eq!(
        query_rows(&e1_recreated, "SELECT id, a, b FROM t"),
        vec![vec![
            Value::Int64(1),
            Value::text("fresh"),
            Value::Int64(778)
        ]]
    );
    execute_sql(&e1_recreated, "DELETE FROM t WHERE id = 1").unwrap();
    assert!(query_rows(&e1_recreated, "SELECT * FROM t").is_empty());

    // 4. Multi-schema engine without Statement attached (`execute_sql_in_txn` directly on Txn)
    //    must unconditionally bypass the plan cache so search_path queries never collide.
    let e3 = Engine::create(Arc::new(SimVfs::new(9103)), EngineConfig::default()).unwrap();
    execute_sql(&e3, "CREATE SCHEMA s2").unwrap();
    execute_sql(
        &e3,
        "CREATE TABLE public.items (id BIGINT PRIMARY KEY, src TEXT)",
    )
    .unwrap();
    execute_sql(
        &e3,
        "CREATE TABLE s2.items (id BIGINT PRIMARY KEY, src TEXT)",
    )
    .unwrap();
    execute_sql(&e3, "INSERT INTO public.items VALUES (1, 'from_public')").unwrap();
    execute_sql(&e3, "INSERT INTO s2.items VALUES (1, 'from_s2')").unwrap();

    // Direct Txn call without Statement attached.
    {
        let mut tx = e3.begin();
        assert_eq!(
            unwrap_rows(execute_sql_in_txn(&mut tx, "SELECT src FROM items").unwrap()),
            vec![vec![Value::text("from_public")]]
        );
        tx.commit().unwrap();
    }
    // Now query with search_path = s2, public via Statement.
    let stmt_s2 =
        Arc::new(Statement::new().with_search_path(vec!["s2".to_owned(), "public".to_owned()]));
    assert_eq!(
        unwrap_rows(execute_sql_with(&e3, "SELECT src FROM items", &stmt_s2).unwrap()),
        vec![vec![Value::text("from_s2")]]
    );
}

#[test]
fn schema_first_search_path_qualified_views_and_generated_always_rules() {
    use rizzdb_query::{Statement, execute_sql_with};

    let unwrap_rows = |res: SqlResult| match res {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<Vec<Value>>>(),
        other => panic!("expected query result, got {other:?}"),
    };

    let e = Engine::create(Arc::new(SimVfs::new(9201)), EngineConfig::default()).unwrap();
    execute_sql(&e, "CREATE SCHEMA s1").unwrap();
    execute_sql(&e, "CREATE SCHEMA s2").unwrap();
    execute_sql(&e, "CREATE TABLE s1.t (id BIGINT PRIMARY KEY, src TEXT)").unwrap();
    execute_sql(&e, "CREATE TABLE s2.t (id BIGINT PRIMARY KEY, src TEXT)").unwrap();
    execute_sql(&e, "INSERT INTO s1.t VALUES (1, 'from_s1')").unwrap();
    execute_sql(&e, "INSERT INTO s2.t VALUES (1, 'from_s2')").unwrap();

    // 1. Canonical schema-qualified CREATE VIEW (base table + nested view + wildcard expansion)
    //    must remain invariant across arbitrary later search_path changes.
    let sp_s1 =
        Arc::new(Statement::new().with_search_path(vec!["s1".to_owned(), "public".to_owned()]));
    let sp_s2 =
        Arc::new(Statement::new().with_search_path(vec!["s2".to_owned(), "public".to_owned()]));
    execute_sql_with(&e, "CREATE VIEW v_base AS SELECT * FROM t", &sp_s1).unwrap();
    execute_sql_with(
        &e,
        "CREATE VIEW v_nested AS SELECT id, src FROM v_base",
        &sp_s1,
    )
    .unwrap();

    // Querying both views under search_path = s2, public must still read s1.t!
    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT id, src FROM s1.v_base", &sp_s2).unwrap()),
        vec![vec![Value::Int64(1), Value::text("from_s1")]]
    );
    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT id, src FROM s1.v_nested", &sp_s2).unwrap()),
        vec![vec![Value::Int64(1), Value::text("from_s1")]]
    );

    // 2. Schema-first search_path resolution: view in s1 shadows base table in s2 under (s1, s2),
    //    while base table in s2 wins under (s2, s1).
    execute_sql(
        &e,
        "CREATE TABLE s2.rel (id BIGINT PRIMARY KEY, origin TEXT)",
    )
    .unwrap();
    execute_sql(&e, "INSERT INTO s2.rel VALUES (1, 'table_s2')").unwrap();
    execute_sql(
        &e,
        "CREATE VIEW s1.rel AS SELECT 1 AS id, 'view_s1' AS origin",
    )
    .unwrap();

    let sp_12 = Arc::new(Statement::new().with_search_path(vec!["s1".to_owned(), "s2".to_owned()]));
    let sp_21 = Arc::new(Statement::new().with_search_path(vec!["s2".to_owned(), "s1".to_owned()]));
    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT origin FROM rel", &sp_12).unwrap()),
        vec![vec![Value::text("view_s1")]]
    );
    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT origin FROM rel", &sp_21).unwrap()),
        vec![vec![Value::text("table_s2")]]
    );

    // 3. GENERATED ALWAYS AS IDENTITY: OVERRIDING USER VALUE SELECT + ON CONFLICT DO UPDATE.
    execute_sql(
        &e,
        "CREATE TABLE id_always (
            id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            label TEXT NOT NULL
        )",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE src_rows (k BIGINT PRIMARY KEY, label TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &e,
        "INSERT INTO src_rows VALUES (900, 'alpha'), (901, 'beta')",
    )
    .unwrap();

    // Without OVERRIDING, INSERT ... SELECT targeting GENERATED ALWAYS column must fail.
    let err = execute_sql(
        &e,
        "INSERT INTO id_always (id, label) SELECT k, label FROM src_rows ORDER BY k",
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("cannot insert a non-DEFAULT value"),
        "unexpected error: {err}"
    );

    // With OVERRIDING USER VALUE, selected identity values (900, 901) are ignored and generated.
    execute_sql(
        &e,
        "INSERT INTO id_always (id, label) OVERRIDING USER VALUE SELECT k, label FROM src_rows ORDER BY k",
    )
    .unwrap();
    assert_eq!(
        query_rows(&e, "SELECT id, label FROM id_always ORDER BY id"),
        vec![
            vec![Value::Int64(1), Value::text("alpha")],
            vec![Value::Int64(2), Value::text("beta")],
        ]
    );

    // ON CONFLICT DO UPDATE assigning non-DEFAULT to GENERATED ALWAYS column must fail.
    let err = execute_sql(
        &e,
        "INSERT INTO id_always (id, label) OVERRIDING SYSTEM VALUE VALUES (1, 'new')
         ON CONFLICT (id) DO UPDATE SET id = 42, label = EXCLUDED.label",
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("can only be updated to DEFAULT"),
        "unexpected error: {err}"
    );

    // ON CONFLICT DO UPDATE updating non-identity column succeeds cleanly.
    execute_sql(
        &e,
        "INSERT INTO id_always (id, label) OVERRIDING SYSTEM VALUE VALUES (1, 'alpha_upd')
         ON CONFLICT (id) DO UPDATE SET label = EXCLUDED.label",
    )
    .unwrap();
    assert_eq!(
        query_rows(&e, "SELECT id, label FROM id_always ORDER BY id"),
        vec![
            vec![Value::Int64(1), Value::text("alpha_upd")],
            vec![Value::Int64(2), Value::text("beta")],
        ]
    );
}

#[test]
fn single_user_schema_search_path_cache_isolation_and_dml_ddl_shadowing() {
    use rizzdb_query::{Statement, execute_sql_with};

    let unwrap_rows = |res: SqlResult| match res {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<Vec<Value>>>(),
        other => panic!("expected query result, got {other:?}"),
    };

    let e = Engine::create(Arc::new(SimVfs::new(0x44_0010)), EngineConfig::default()).unwrap();

    // 1. Single user schema (`rizzdb` matching `$user`) + `public`: switching between
    //    `["$user", "public"]` and `["public"]` must never hit a stale PlanCache/WriteShapeCache
    //    entry from the other schema.
    execute_sql(&e, "CREATE SCHEMA rizzdb").unwrap();
    execute_sql(
        &e,
        "CREATE TABLE rizzdb.t (id BIGINT PRIMARY KEY, v BIGINT)",
    )
    .unwrap();
    execute_sql(&e, "INSERT INTO rizzdb.t VALUES (1, 10)").unwrap();
    execute_sql(
        &e,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, v BIGINT)",
    )
    .unwrap();
    execute_sql(&e, "INSERT INTO public.t VALUES (1, 20)").unwrap();

    let sp_user_pub =
        Arc::new(Statement::new().with_search_path(vec!["$user".to_owned(), "public".to_owned()]));
    let sp_pub = Arc::new(Statement::new().with_search_path(vec!["public".to_owned()]));

    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT v FROM t WHERE id = 1", &sp_user_pub).unwrap()),
        vec![vec![Value::Int64(10)]]
    );
    assert_eq!(
        unwrap_rows(execute_sql_with(&e, "SELECT v FROM t WHERE id = 1", &sp_pub).unwrap()),
        vec![vec![Value::Int64(20)]]
    );

    execute_sql_with(&e, "UPDATE t SET v = 11 WHERE id = 1", &sp_user_pub).unwrap();
    execute_sql_with(&e, "UPDATE t SET v = 22 WHERE id = 1", &sp_pub).unwrap();
    assert_eq!(
        query_rows(&e, "SELECT v FROM rizzdb.t WHERE id = 1"),
        vec![vec![Value::Int64(11)]]
    );
    assert_eq!(
        query_rows(&e, "SELECT v FROM public.t WHERE id = 1"),
        vec![vec![Value::Int64(22)]]
    );

    execute_sql_with(&e, "DELETE FROM t WHERE id = 1", &sp_pub).unwrap();
    assert_eq!(
        query_rows(&e, "SELECT COUNT(*) FROM public.t"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        query_rows(&e, "SELECT v FROM rizzdb.t WHERE id = 1"),
        vec![vec![Value::Int64(11)]]
    );

    // 2. Schema-first search_path for DML and DDL:
    //    view `rizzdb.x` shadows base table `public.x`; table `rizzdb.y` shadows view `public.y`.
    execute_sql(&e, "CREATE TABLE public.x (a BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&e, "INSERT INTO public.x VALUES (1)").unwrap();
    execute_sql(&e, "CREATE VIEW rizzdb.x AS SELECT 2::BIGINT AS a").unwrap();
    execute_sql(&e, "CREATE TABLE rizzdb.y (a BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&e, "CREATE VIEW public.y AS SELECT 1::BIGINT AS a").unwrap();

    for bad_dml_or_ddl in [
        "INSERT INTO x VALUES (99)",
        "UPDATE x SET a = 99 WHERE a = 1",
        "DELETE FROM x WHERE a = 1",
        "TRUNCATE TABLE x",
        "ALTER TABLE x ADD COLUMN b BIGINT",
        "DROP TABLE x",
        "DROP TABLE IF EXISTS x",
    ] {
        assert!(
            execute_sql_with(&e, bad_dml_or_ddl, &sp_user_pub).is_err(),
            "{bad_dml_or_ddl:?} must fail because rizzdb.x is a view shadowing public.x"
        );
    }
    assert_eq!(
        query_rows(&e, "SELECT a FROM public.x"),
        vec![vec![Value::Int64(1)]],
        "public.x must remain untouched"
    );

    for bad_drop_view in ["DROP VIEW y", "DROP VIEW IF EXISTS y"] {
        assert!(
            execute_sql_with(&e, bad_drop_view, &sp_user_pub).is_err(),
            "{bad_drop_view:?} must fail because rizzdb.y is a table shadowing public.y"
        );
    }
    assert_eq!(
        query_rows(&e, "SELECT a FROM public.y"),
        vec![vec![Value::Int64(1)]],
        "public.y must remain untouched"
    );

    // 3. Sequence in earlier schema shadows a base table in a later schema across SELECT/DML/DDL.
    execute_sql(&e, "CREATE TABLE public.z (a BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&e, "INSERT INTO public.z VALUES (7)").unwrap();
    execute_sql(&e, "CREATE SEQUENCE rizzdb.z").unwrap();
    for shadowed_by_seq in [
        "SELECT a FROM z",
        "INSERT INTO z VALUES (8)",
        "DROP TABLE z",
    ] {
        assert!(
            execute_sql_with(&e, shadowed_by_seq, &sp_user_pub).is_err(),
            "{shadowed_by_seq:?} must fail because sequence rizzdb.z shadows public.z"
        );
    }
    assert_eq!(
        query_rows(&e, "SELECT a FROM public.z"),
        vec![vec![Value::Int64(7)]],
        "public.z must remain untouched"
    );
}

#[test]
#[allow(clippy::disallowed_methods)]
fn autocommit_ddl_retries_transient_write_conflicts_under_concurrency() {
    let e = Arc::new(
        Engine::create(Arc::new(SimVfs::new(0x44_0020)), EngineConfig::default()).unwrap(),
    );
    execute_sql(
        &e,
        "CREATE TABLE base_t (id BIGINT PRIMARY KEY, payload JSONB)",
    )
    .unwrap();

    // Concurrently execute autocommit DDL (CREATE/DROP TABLE, VIEW, SEQUENCE, SCHEMA) across
    // 4 threads so catalog versions advance mid-flight; bounded retry must prevent spurious
    // transient `WriteConflict` failures.
    let mut handles = Vec::new();
    for worker in 0..4usize {
        let eng = Arc::clone(&e);
        handles.push(std::thread::spawn(move || {
            for round in 0..10usize {
                let tag = format!("w{worker}_r{round}");
                execute_sql(
                    &eng,
                    &format!("CREATE TABLE tbl_{tag} (id BIGINT PRIMARY KEY, v TEXT)"),
                )
                .unwrap();
                execute_sql(
                    &eng,
                    &format!("CREATE VIEW vw_{tag} AS SELECT id FROM tbl_{tag}"),
                )
                .unwrap();
                execute_sql(&eng, &format!("CREATE SEQUENCE seq_{tag}")).unwrap();
                execute_sql(&eng, &format!("DROP VIEW vw_{tag}")).unwrap();
                execute_sql(&eng, &format!("DROP SEQUENCE seq_{tag}")).unwrap();
                execute_sql(&eng, &format!("DROP TABLE tbl_{tag}")).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Explicit user transactions still surface WriteConflict on concurrent catalog publish
    // (no silent retry inside BEGIN ... COMMIT).
    let mut tx1 = e.begin();
    execute_sql_in_txn(&mut tx1, "CREATE TABLE explicit_a (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&e, "CREATE TABLE explicit_b (id BIGINT PRIMARY KEY)").unwrap();
    assert!(
        matches!(tx1.commit(), Err(rizzdb_core::Error::WriteConflict { .. })),
        "explicit DDL txn must not silently retry over a concurrent catalog commit"
    );
}
