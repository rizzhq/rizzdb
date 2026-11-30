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
