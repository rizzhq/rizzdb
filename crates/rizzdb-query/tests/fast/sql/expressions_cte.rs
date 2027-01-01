use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

#[test]
fn phase44_in_like_distinct_and_offset() {
    let vfs = Arc::new(SimVfs::new(4402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            category TEXT,
            name TEXT,
            tag BIGINT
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
            vec![Value::text("books")],
            vec![Value::text("music")],
            vec![Value::Null],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT category FROM products ORDER BY category ASC LIMIT 1 OFFSET 1"
        ),
        vec![vec![Value::text("music")]]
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
            Value::Int32(7),
            Value::Int32(-5),
            Value::text("AHOJ"),
            Value::Int64(5),
            Value::text("rizz"),
        ]]
    );

    execute_sql(
        &engine,
        "CREATE TABLE orders (
            id BIGINT PRIMARY KEY,
            region TEXT,
            item TEXT,
            qty BIGINT,
            price BIGINT,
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
                Value::Int32(1),
                Value::text("none"),
                Value::text("book"),
                Value::Int64(3)
            ],
            vec![
                Value::Int64(2),
                Value::Int32(1),
                Value::text("vip"),
                Value::text("vinyl"),
                Value::Int64(10)
            ],
            vec![
                Value::Int64(3),
                Value::Int32(2),
                Value::text("none"),
                Value::text("poster"),
                Value::Int64(1)
            ],
            vec![
                Value::Int64(4),
                Value::Int32(2),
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
        "CREATE TABLE customers (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE orders (id BIGINT PRIMARY KEY, customer_id BIGINT, status TEXT, amount BIGINT)",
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
        Err(Error::CardinalityViolation { .. })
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

/// Statements with very long flat chains do not overflow the stack: `AND`, `OR` and `IN`
/// lists of any length run (their trees are balanced), an arithmetic chain past the cap is
/// refused at parse time.
#[test]
fn very_long_chains_run_or_are_refused() {
    let engine = Engine::create(Arc::new(SimVfs::new(9102)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t VALUES (1, 10), (2, 20), (30000, 30)",
    )
    .unwrap();
    let n = 4_000;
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
    let err = execute_sql(&engine, &sum(500)).unwrap_err();
    assert!(err.to_string().contains("maximum operator chain"), "{err}");
    let product = format!("SELECT v * {} FROM t", vec!["1"; 500].join(" * "));
    assert!(execute_sql(&engine, &product).is_err());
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
    execute_sql(
        &engine,
        "CREATE TABLE f (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT)",
    )
    .unwrap();
    let rows: Vec<(i64, Option<i64>, i64)> = (0..600i64)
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
    ] {
        assert!(execute_sql(&engine, &sql).is_err(), "{sql}");
    }
    // A derived table or `WITH` item that only renames and filters flattens into its outer
    // statement: the outer filter reaches the key, and the plan run is the plain statement's.
    let plan = |sql: &str| {
        let SqlResult::Explain(text) =
            execute_sql(&engine, &format!("EXPLAIN ANALYZE {sql}")).unwrap()
        else {
            panic!("expected EXPLAIN ANALYZE");
        };
        // The access path under the output projection, whose names differ by the renames
        // (and a filter's, whose conjuncts may come in another order).
        let ran = text.split("\nRows:").next().unwrap();
        assert!(ran.contains("RowPointLookup f key=7"), "{sql}:\n{ran}");
        ran.lines()
            .skip(1)
            .filter(|l| !l.trim_start().starts_with("Filter"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let plain = plan("SELECT id, v FROM f WHERE id = 7 AND v > -10");
    for sql in [
        "SELECT * FROM (SELECT id, v FROM f WHERE v > -10) d WHERE d.id = 7",
        "WITH t (i, w) AS (SELECT id, v FROM f) SELECT i, w FROM t WHERE i = 7 AND w > -10",
        "SELECT x.id, x.v FROM (SELECT * FROM (SELECT id, v FROM f) a WHERE v > -10) x \
         WHERE x.id = 7",
    ] {
        assert_eq!(plan(sql), plain, "{sql}");
    }
    // A shorter alias list renames the leading columns and keeps the rest, as in PostgreSQL.
    assert_eq!(
        query_rows(
            &engine,
            &format!("WITH t (a, b) AS ({inner}) SELECT a, s FROM t ORDER BY a LIMIT 3")
        ),
        query_rows(
            &engine,
            &format!("WITH t AS ({inner}) SELECT k, s FROM t ORDER BY k LIMIT 3")
        )
    );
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
                "CREATE TABLE docs (id BIGINT PRIMARY KEY, grp BIGINT, body TEXT, tag TEXT) \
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

/// Outer `WHERE` over a grouped or ungrouped CTE/derived table pushes down into `HAVING` /
/// `WHERE` when sound, and falls back to columnar `VirtualTable` batches (supporting joins,
/// range/text pushdown, `DISTINCT`/`LIMIT` inner queries, and expression safety) otherwise.
#[test]
fn cte_and_derived_filter_pushdown_and_columnar_materialization() {
    let e = Engine::create(Arc::new(SimVfs::new(9721)), EngineConfig::default()).unwrap();
    execute_sql(
        &e,
        "CREATE TABLE f (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, amt BIGINT NOT NULL, tag TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE d (k BIGINT PRIMARY KEY, label TEXT NOT NULL)",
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
            id BIGINT PRIMARY KEY, \
            cat_id BIGINT NOT NULL, \
            sku TEXT NOT NULL, \
            name TEXT NOT NULL, \
            brand TEXT NOT NULL, \
            price_cents BIGINT NOT NULL, \
            stock BIGINT NOT NULL, \
            description TEXT NOT NULL, \
            tags TEXT NOT NULL\
        )",
    )
    .unwrap();
    execute_sql(
        &e,
        "CREATE TABLE cats (id BIGINT PRIMARY KEY, label TEXT NOT NULL)",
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
        super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(&e, low_stock_sql, st)?
            else {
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
        super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(&e, pk_expr_sql, st)? else {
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
    let join_rows = super::under(pool.statement(), |st| {
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(&e, join_sql, st)? else {
            panic!("expected query");
        };
        Ok(rs.to_rows())
    })
    .unwrap();
    assert_eq!(join_rows.len(), 5);
    assert_eq!(join_rows[0][0], Value::Int64(2_000));
    assert_eq!(join_rows[0][2], Value::text("Office"));
}

#[test]
fn vectorized_expr_case_dict_and_derived_flattening() {
    let engine = Engine::create(Arc::new(SimVfs::new(7920)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ev ( \
             id BIGINT PRIMARY KEY, \
             sess TEXT, \
             ev_type TEXT, \
             status TEXT, \
             ts BIGINT NOT NULL, \
             amt BIGINT, \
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
                Value::Int32(3),
                Value::Int64(1),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0)
            ],
            vec![
                Value::Int32(4),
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
        "CREATE TABLE all_nulls (id BIGINT PRIMARY KEY, tag TEXT) WITH (storage = 'column')",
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
            Value::Int32(-1),
        ]]
    );

    // 5. Checked division-by-zero and integer overflow in vectorized scan expressions fail cleanly.
    let div_err = execute_sql(&engine, "SELECT amt / denom FROM ev WHERE id = 3").unwrap_err();
    assert!(matches!(div_err, Error::DivisionByZero), "{div_err:?}");

    // 6. Single-use CTE flattening under GROUP BY + HAVING + ORDER BY + LIMIT.
    let cte_q = "WITH base AS (SELECT (ts - 1000) / 100 AS bkt, amt FROM ev WHERE amt IS NOT NULL) \
                 SELECT bkt, SUM(amt) AS total FROM base GROUP BY bkt HAVING SUM(amt) >= 600 ORDER BY total DESC LIMIT 1";
    assert_eq!(
        query_rows(&engine, cte_q),
        vec![vec![Value::Int64(2), Value::Int64(1399)]]
    );
}

#[test]
fn case_int_bands_matches_general_case_and_handles_nulls() {
    let engine = Engine::create(Arc::new(SimVfs::new(4499)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE samples (id BIGINT PRIMARY KEY, v BIGINT) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO samples VALUES
            (1, -10), (2, 0), (3, 99), (4, 100), (5, 250), (6, 251), (7, 1000), (8, NULL)",
    )
    .unwrap();
    engine.checkpoint().unwrap();

    // Mixed `<`, `<=`, and flipped `lit > col` with ELSE literal.
    let banded = query_rows(
        &engine,
        "SELECT id,
                CASE
                    WHEN v < 0 THEN 0
                    WHEN v < 100 THEN 1
                    WHEN v <= 250 THEN 2
                    WHEN 1000 > v THEN 3
                    ELSE 4
                END AS b
         FROM samples
         ORDER BY id ASC",
    );
    assert_eq!(
        banded,
        vec![
            vec![Value::Int64(1), Value::Int32(0)],
            vec![Value::Int64(2), Value::Int32(1)],
            vec![Value::Int64(3), Value::Int32(1)],
            vec![Value::Int64(4), Value::Int32(2)],
            vec![Value::Int64(5), Value::Int32(2)],
            vec![Value::Int64(6), Value::Int32(3)],
            vec![Value::Int64(7), Value::Int32(4)],
            vec![Value::Int64(8), Value::Int32(4)], // NULL falls through to ELSE
        ]
    );

    // Without ELSE -> out-of-range and NULL produce NULL; works in GROUP BY.
    let no_else = query_rows(
        &engine,
        "SELECT CASE WHEN v < 100 THEN 10 WHEN v <= 250 THEN 20 END AS b, COUNT(*)
         FROM samples
         GROUP BY CASE WHEN v < 100 THEN 10 WHEN v <= 250 THEN 20 END
         ORDER BY b ASC",
    );
    assert_eq!(
        no_else,
        vec![
            vec![Value::Int32(10), Value::Int64(3)],
            vec![Value::Int32(20), Value::Int64(2)],
            vec![Value::Null, Value::Int64(3)],
        ]
    );
}

/// Mixed-scale `Decimal` branches in `CASE` and `COALESCE` must be widened losslessly to their
/// common scale (never silently reinterpreted at the first row's scale), and overflow or
/// incompatible branch types must return an error instead of corrupting or panicking.
#[test]
fn case_and_coalesce_mixed_decimal_scales_reconcile_safely() {
    let engine = Engine::create(
        Arc::new(SimVfs::new(712)),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE decs (id BIGINT PRIMARY KEY, d1 DECIMAL(10, 1), d2 DECIMAL(10, 2))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO decs VALUES \
            (1, DECIMAL '1.5', DECIMAL '1.50'), \
            (2, NULL, DECIMAL '1.50'), \
            (3, DECIMAL '2.0', DECIMAL '0.75')",
    )
    .unwrap();

    let d150 = Value::decimal(150, 2).unwrap();
    let d075 = Value::decimal(75, 2).unwrap();

    // 1. CASE returning scale-1 (1.5) for id=1 and scale-2 (1.50, 0.75) for id=2,3 must widen
    //    row 1 to 1.50 (units=150, scale=2) rather than misinterpreting row 2's 150 as 15.0.
    let case_rows = query_rows(
        &engine,
        "SELECT id, CASE WHEN id = 1 THEN d1 ELSE d2 END AS v FROM decs ORDER BY id ASC",
    );
    assert_eq!(
        case_rows,
        vec![
            vec![Value::Int64(1), d150.clone()],
            vec![Value::Int64(2), d150.clone()],
            vec![Value::Int64(3), d075.clone()],
        ]
    );

    // 2. COALESCE(d1, d2) with row 1 picking d1 (1.5 -> 1.50), row 2 picking d2 (1.50),
    //    row 3 picking d1 (2.0 -> 2.00), plus DISTINCT & ORDER BY on the mixed-scale result.
    let d200 = Value::decimal(200, 2).unwrap();
    let coal_rows = query_rows(
        &engine,
        "SELECT DISTINCT COALESCE(d1, d2) AS v FROM decs ORDER BY v ASC",
    );
    assert_eq!(coal_rows, vec![vec![d150.clone()], vec![d200.clone()]]);

    // 3. ORDER BY an unprojected mixed-scale CASE expression sorts by numeric value cleanly.
    let ordered = query_rows(
        &engine,
        "SELECT id FROM decs ORDER BY CASE WHEN id = 1 THEN d1 ELSE d2 END ASC, id ASC",
    );
    assert_eq!(
        ordered,
        vec![
            vec![Value::Int64(3)], // 0.75
            vec![Value::Int64(1)], // 1.50
            vec![Value::Int64(2)], // 1.50
        ]
    );

    // 4. A string literal beside a Decimal branch takes its type and fails like a cast.
    let bad = execute_sql(
        &engine,
        "SELECT CASE WHEN id = 1 THEN d1 ELSE 'oops' END FROM decs",
    );
    assert!(
        matches!(bad, Err(rizzdb_core::Error::InvalidValue { .. })),
        "expected a cast error for 'oops' as Decimal, got {bad:?}"
    );

    // 5. 18-digit decimal rescaling now succeeds via 128-bit DECIMAL(38, 2), while > 38-digit
    //    rescaling overflow returns InvalidValue cleanly.
    execute_sql(
        &engine,
        "CREATE TABLE big_decs (id BIGINT PRIMARY KEY, a DECIMAL(18, 0), b DECIMAL(18, 2))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO big_decs VALUES \
            (1, DECIMAL '999999999999999999', DECIMAL '0.01'), \
            (2, DECIMAL '1', DECIMAL '0.01')",
    )
    .unwrap();
    let widened = query_rows(
        &engine,
        "SELECT CASE WHEN id = 1 THEN a ELSE b END FROM big_decs ORDER BY id",
    );
    assert_eq!(
        widened,
        vec![
            vec![Value::decimal(99_999_999_999_999_999_900, 2).unwrap()],
            vec![Value::decimal(1, 2).unwrap()],
        ]
    );

    execute_sql(
        &engine,
        "CREATE TABLE max_decs (id BIGINT PRIMARY KEY, a DECIMAL(38, 0), b DECIMAL(38, 2))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO max_decs VALUES \
            (1, DECIMAL '99999999999999999999999999999999999999', DECIMAL '0.01'), \
            (2, DECIMAL '1', DECIMAL '0.01')",
    )
    .unwrap();
    let overflow = execute_sql(
        &engine,
        "SELECT CASE WHEN id = 1 THEN a ELSE b END FROM max_decs",
    );
    assert!(
        matches!(overflow, Err(rizzdb_core::Error::NumericOverflow)),
        "expected NumericOverflow on 38-digit decimal rescale overflow, got {overflow:?}"
    );
}

#[test]
fn single_statement_safety_param_cap_in_subquery_type_errors_and_linear_distinct() {
    let engine = Engine::create(Arc::new(SimVfs::new(6601)), EngineConfig::default()).unwrap();

    // 1. Parameter index cap ($N > 32,767 rejected cleanly without OOM).
    assert!(matches!(
        rizzdb_query::prepare_sql("SELECT $2000000000"),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));
    assert!(matches!(
        rizzdb_query::prepare_sql("SELECT $32768"),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));
    assert!(rizzdb_query::prepare_sql("SELECT $32767").is_ok());

    // 2. Type-mismatched NULLIF, simple CASE, and fallback MIN/MAX return InvalidQuery (no panic).
    // An untyped literal takes the other operand's type: 'a' is no integer (as in PostgreSQL).
    assert!(matches!(
        execute_sql(&engine, "SELECT NULLIF(1, 'a')"),
        Err(rizzdb_core::Error::InvalidValue { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, "SELECT CASE 1 WHEN 'a' THEN 10 ELSE 20 END"),
        Err(rizzdb_core::Error::InvalidValue { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, "SELECT CASE 1 WHEN 'a'::text THEN 10 ELSE 20 END"),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));

    execute_sql(
        &engine,
        "CREATE TABLE mixed_t (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO mixed_t VALUES (1, 10), (2, 20)").unwrap();
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT MIN(CASE WHEN id = 1 THEN 1 ELSE 'a' END) FROM mixed_t"
        ),
        Err(rizzdb_core::Error::InvalidQuery { .. } | rizzdb_core::Error::InvalidValue { .. })
    ));

    // 3. Large IN (SELECT ...) compiles to hashed set (no stack overflow at 20,000 rows),
    //    and empty IN subquery still validates the LHS column / expression!
    execute_sql(
        &engine,
        "CREATE TABLE big (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)",
    )
    .unwrap();
    let tid = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("big"))
        .unwrap();
    let mut tx = engine.begin();
    let rows: Vec<rizzdb_core::Row> = (0..2_000i64)
        .map(|i| rizzdb_core::Row::new(vec![Value::Int64(i), Value::Int64(i)]))
        .collect();
    tx.insert_batch(tid, rows).unwrap();
    tx.commit().unwrap();

    // Column LHS IN (2,000 rows)
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM big WHERE v IN (SELECT id FROM big WHERE id < 2000)"
        ),
        vec![vec![Value::Int64(2_000)]]
    );
    // Computed expression LHS IN (1,200 rows) via expr_eval InSet
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM big WHERE v + 1 IN (SELECT id FROM big WHERE id < 1200)"
        ),
        vec![vec![Value::Int64(1_199)]]
    );
    // Empty subquery MUST still bind and reject unknown LHS columns!
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT id FROM big WHERE nonexistent_col IN (SELECT id FROM big WHERE id < 0)"
        ),
        Err(rizzdb_core::Error::UnknownColumnName { .. })
    ));
    // Untyped string literal fails 22P02 when invalid for subquery type; explicit ::text fails type mismatch.
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT id FROM big WHERE 'text' IN (SELECT id FROM big WHERE id < 5)"
        ),
        Err(rizzdb_core::Error::InvalidValue { .. })
    ));
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT id FROM big WHERE 'text'::text IN (SELECT id FROM big WHERE id < 5)"
        ),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));

    // 4. Fallback SELECT DISTINCT over 2,000 computed rows runs in O(N) time (no O(N^2) stall).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM (SELECT DISTINCT id + 0 AS k FROM big) x"
        ),
        vec![vec![Value::Int64(2_000)]]
    );
}

#[test]
fn query_memory_pool_meters_cross_join_fts_pk_range_and_cooperative_cancellation() {
    let engine = Engine::create(Arc::new(SimVfs::new(6602)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nums (id BIGINT PRIMARY KEY, txt TEXT NOT NULL)",
    )
    .unwrap();
    let tid = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("nums"))
        .unwrap();
    let mut tx = engine.begin();
    // Distinct payloads: identical strings share one dictionary entry in a result column.
    let rows: Vec<rizzdb_core::Row> = (0..1_000i64)
        .map(|i| {
            let payload = format!("quantum {i} {}", "w".repeat(1024));
            rizzdb_core::Row::new(vec![Value::Int64(i), Value::text(&payload)])
        })
        .collect();
    tx.insert_batch(tid, rows).unwrap();
    tx.commit().unwrap();
    execute_sql(&engine, "CREATE FULLTEXT INDEX idx_nums_fts ON nums (txt)").unwrap();

    // 1. Cross-join output is charged incrementally to QueryMemoryPool (not bypassed!).
    let small_pool = rizzdb_query::QueryMemoryPool::new(512 * 1024);
    let err = {
        let st = small_pool.statement();
        {
            let ro = engine.begin_read_only();
            st.run(&ro, || {rizzdb_query::execute_sql_query(
                &ro,
                "SELECT a.id, b.id FROM nums a CROSS JOIN nums b WHERE a.id < 500 AND b.id < 500",
            )})
        }
    }
    .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on cross-join, got {err:?}"
    );
    assert_eq!(small_pool.used(), 0, "pool charges refunded on error");

    // 2. FTS pushdown (OR/NOT full scan path) is metered by QueryMemoryPool.
    let tiny_pool = rizzdb_query::QueryMemoryPool::new(64 * 1024);
    let err = {
        let st = tiny_pool.statement();
        {
            let ro = engine.begin_read_only();
            st.run(&ro, || {
                rizzdb_query::execute_sql_query(
                    &ro,
                    "SELECT id, txt FROM nums WHERE fts_match('quantum') OR id >= 0",
                )
            })
        }
    }
    .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on FTS pushdown, got {err:?}"
    );
    assert_eq!(tiny_pool.used(), 0);

    // 3. PkRangeFastPath is metered by QueryMemoryPool.
    let prep =
        rizzdb_query::prepare_sql("SELECT id, txt FROM nums WHERE id >= $1 AND id <= $2").unwrap();
    let err = {
        let st = tiny_pool.statement();
        {
            let ro = engine.begin_read_only();
            st.run(&ro, || {
                prep.query(&ro, &[Value::Int64(0), Value::Int64(999)])
            })
        }
    }
    .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on PkRangeFastPath, got {err:?}"
    );
    assert_eq!(tiny_pool.used(), 0);

    // 4. Cooperative cancellation token aborts a heavy cross-join immediately with QueryCancelled.
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let err = {
        let st = std::sync::Arc::new(rizzdb_query::Statement::new().with_cancel_flag(cancelled));
        {
            let ro = engine.begin_read_only();
            st.run(&ro, || {
                rizzdb_query::execute_sql_query(
                    &ro,
                    "SELECT COUNT(*) FROM nums a CROSS JOIN nums b",
                )
            })
        }
    }
    .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
}

#[test]
fn sql_semantics_unification_and_edge_cases() {
    let engine = Engine::create(Arc::new(SimVfs::new(6603)), EngineConfig::default()).unwrap();

    // 1. i64::MIN, nested block comments, CHAR_LENGTH, and SUBSTR(s, 0, n) PostgreSQL/SQLite parity.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT -9223372036854775808 /* outer /* nested */ comment */, CHAR_LENGTH('český'), SUBSTR('hello', 0, 2), SUBSTR('hello', 0, 1), SUBSTR('hello', -1, 4), SUBSTR('hello', 0)"
        ),
        vec![vec![
            Value::Int64(i64::MIN),
            Value::Int64(5),
            Value::text("h"),
            Value::text(""),
            Value::text("he"),
            Value::text("hello"),
        ]]
    );
    assert!(execute_sql(&engine, "SELECT 1 /* unterminated").is_err());
    assert_eq!(
        query_rows(&engine, "SELECT -9223372036854775809"),
        vec![vec![Value::decimal(-9_223_372_036_854_775_809, 0).unwrap()]]
    );
    assert!(execute_sql(&engine, "SELECT -100000000000000000000000000000000000000").is_err());

    // 2. Case-insensitive identifiers across DDL, INSERT, UPDATE, SELECT, ORDER BY, and Decimal
    //    numeric literal coercion + column defaults on omitted INSERT columns.
    execute_sql(
        &engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, price DECIMAL(10, 2) NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE items ADD COLUMN bonus DECIMAL(10, 2) NOT NULL DEFAULT 5.25",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items (ID, Name, PRICE) VALUES (1, 'Alpha', 10.50), (2, 'Beta', 20)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO items (id, name, price, bonus) VALUES (3, 'Gamma', 9.50, 1.75)",
    )
    .unwrap();
    execute_sql(&engine, "UPDATE items SET PRICE = 12.25 WHERE ID = 1").unwrap();

    // Omitted `bonus` gets its TableDef default (5.25), and integer/float literals coerce to Decimal.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ID, NAME, price, bonus FROM items ORDER BY ID ASC"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::text("Alpha"),
                Value::decimal(1225, 2).unwrap(),
                Value::decimal(525, 2).unwrap(),
            ],
            vec![
                Value::Int64(2),
                Value::text("Beta"),
                Value::decimal(2000, 2).unwrap(),
                Value::decimal(525, 2).unwrap(),
            ],
            vec![
                Value::Int64(3),
                Value::text("Gamma"),
                Value::decimal(950, 2).unwrap(),
                Value::decimal(175, 2).unwrap(),
            ],
        ]
    );

    // 3. SUM(Decimal) and AVG(Decimal) parity across plain planner and scalar WHERE expression path,
    //    plus unary negation and ABS on Decimal.
    let plain_sum = query_rows(&engine, "SELECT SUM(price), AVG(price) FROM items");
    let expr_sum = query_rows(
        &engine,
        "SELECT SUM(price), AVG(price) FROM items WHERE CHAR_LENGTH(name) > 0",
    );
    assert_eq!(plain_sum, expr_sum);
    assert_eq!(plain_sum[0][0], Value::decimal(4175, 2).unwrap());
    assert_eq!(
        query_rows(
            &engine,
            "SELECT -price, ABS(-price) FROM items WHERE ID = 1"
        ),
        vec![vec![
            Value::decimal(-1225, 2).unwrap(),
            Value::decimal(1225, 2).unwrap(),
        ]]
    );

    // 4. ORDER BY non-projected columns (plain planner + LIMIT + aliased columns).
    assert_eq!(
        query_rows(&engine, "SELECT name FROM items ORDER BY id DESC LIMIT 2"),
        vec![vec![Value::text("Gamma")], vec![Value::text("Beta")]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT name AS label FROM items ORDER BY price ASC"
        ),
        vec![
            vec![Value::text("Gamma")],
            vec![Value::text("Alpha")],
            vec![Value::text("Beta")],
        ]
    );

    // 5. Ungrouped column validation even when HAVING yields 0 groups or table is empty.
    assert!(matches!(
        execute_sql(
            &engine,
            "SELECT name, COUNT(*) FROM items GROUP BY id HAVING COUNT(*) > 9999"
        ),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));
    execute_sql(
        &engine,
        "CREATE TABLE empty_t (id BIGINT PRIMARY KEY, v TEXT NOT NULL)",
    )
    .unwrap();
    assert!(matches!(
        execute_sql(&engine, "SELECT v, COUNT(*) FROM empty_t GROUP BY id"),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));

    // 6. NATURAL JOIN (INNER & LEFT) matches on common column names and deduplicates SELECT *.
    execute_sql(
        &engine,
        "CREATE TABLE ja (id BIGINT PRIMARY KEY, aval TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE jb (id BIGINT PRIMARY KEY, bval TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO ja VALUES (1, 'a1'), (2, 'a2')").unwrap();
    execute_sql(&engine, "INSERT INTO jb VALUES (1, 'b1'), (2, 'b2')").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT * FROM ja NATURAL JOIN jb ORDER BY id ASC"),
        vec![
            vec![Value::Int64(1), Value::text("a1"), Value::text("b1")],
            vec![Value::Int64(2), Value::text("a2"), Value::text("b2")],
        ]
    );
    execute_sql(&engine, "INSERT INTO ja VALUES (3, 'a3')").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, aval, bval FROM ja NATURAL LEFT JOIN jb ORDER BY id ASC"
        ),
        vec![
            vec![Value::Int64(1), Value::text("a1"), Value::text("b1")],
            vec![Value::Int64(2), Value::text("a2"), Value::text("b2")],
            vec![Value::Int64(3), Value::text("a3"), Value::Null],
        ]
    );
    assert!(execute_sql(&engine, "SELECT * FROM ja NATURAL CROSS JOIN jb").is_err());
    assert!(execute_sql(&engine, "SELECT * FROM ja NATURAL JOIN jb ON ja.id = jb.id").is_err());

    // 7. Short-circuit AND/OR prevents spurious division by zero in CTE flattening, vec_expr, and
    //    row expr_eval.
    execute_sql(
        &engine,
        "CREATE TABLE div_t (id BIGINT PRIMARY KEY, d BIGINT NOT NULL)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO div_t VALUES (1, 0), (2, 5), (3, 20)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "WITH nz AS (SELECT id, d FROM div_t WHERE ABS(d) > 0) SELECT id FROM nz WHERE 100 / d > 10 ORDER BY id"
        ),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "WITH nz AS (SELECT id, d FROM div_t WHERE d <> 0) SELECT id FROM nz WHERE d > 0 AND 100 / d > 10 ORDER BY id"
        ),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM div_t WHERE (d <> 0) AND (100 / d > 10) ORDER BY id"
        ),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM div_t WHERE (d = 0) OR (100 / d > 10) ORDER BY id"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );

    // 8. Single-ref and multi-ref FTS CTEs produce identical results.
    execute_sql(
        &engine,
        "CREATE TABLE fdocs (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO fdocs VALUES (1, 'rust storage engine'), (2, 'python script'), (3, 'rust sql parser')",
    )
    .unwrap();
    execute_sql(&engine, "CREATE FULLTEXT INDEX idx_fdocs ON fdocs (body)").unwrap();
    let single_ref = query_rows(
        &engine,
        "WITH hits AS (SELECT id, bm25('rust') AS score FROM fdocs WHERE fts_match('rust')) SELECT id FROM hits WHERE score > 0.0 ORDER BY id",
    );
    let multi_ref = query_rows(
        &engine,
        "WITH hits AS (SELECT id, bm25('rust') AS score FROM fdocs WHERE fts_match('rust')) SELECT a.id FROM hits a JOIN hits b ON a.id = b.id WHERE a.score > 0.0 ORDER BY a.id",
    );
    assert_eq!(
        single_ref,
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );
    assert_eq!(single_ref, multi_ref);
}

#[test]
fn decimal_arithmetic_numeric_coercion_operators_and_date_functions() {
    let engine = Engine::create(Arc::new(SimVfs::new(9020)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ledger (
            id BIGINT PRIMARY KEY,
            qty BIGINT,
            rate FLOAT,
            price DECIMAL(10, 2),
            tax DECIMAL(10, 4),
            label TEXT,
            d DATE,
            ts TIMESTAMP
        )",
    )
    .unwrap();
    // Implicit Int64 -> Float64 and Int64 -> Decimal on INSERT, plus space & Z timestamp literals.
    execute_sql(
        &engine,
        "INSERT INTO ledger VALUES
            (1, 2, 0, 10.50, 0.0825, 'alpha', DATE '2024-10-04', TIMESTAMP '2024-10-04 15:23:45.123456'),
            (2, 5, 1.5, 20, 0.1000, 'beta', DATE '2024-01-15', TIMESTAMP '2024-01-15T08:05:09Z'),
            (3, 1, -2, 0.00, 0.0000, NULL, NULL, NULL)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX idx_ledger_rate ON ledger (rate)").unwrap();
    assert!(
        engine
            .settle(std::time::Duration::from_secs(10))
            .expect("settle index")
    );

    // 1. Exact DECIMAL arithmetic (+, -, *, /, %) and mixed Int64/Decimal/Float64 arithmetic.
    let arith = query_rows(
        &engine,
        "SELECT id,
                price + tax,
                price - DECIMAL '0.50',
                price * qty,
                price / 3,
                price % 4
         FROM ledger WHERE id = 1",
    );
    assert_eq!(
        arith,
        vec![vec![
            Value::Int64(1),
            Value::decimal(105_825, 4).unwrap(),
            Value::decimal(1_000, 2).unwrap(),
            Value::decimal(2_100, 2).unwrap(),
            Value::decimal(35_000_000_000_000_000, 16).unwrap(),
            Value::decimal(250, 2).unwrap(),
        ]]
    );
    // Mixed Int64 + Float64 and Decimal + Float64 promote to Float64; Int64 * fixed-point or
    // scientific-notation decimal literal stays exact Decimal (PostgreSQL semantics).
    let promoted = query_rows(
        &engine,
        "SELECT qty + rate, price + rate, qty * 0.5, qty * 5e-1 FROM ledger WHERE id = 2",
    );
    assert_eq!(
        promoted,
        vec![vec![
            Value::float(6.5),
            Value::float(21.5),
            Value::decimal(25, 1).unwrap(),
            Value::decimal(25, 1).unwrap(),
        ]]
    );
    // Division/modulo by zero rejected cleanly.
    assert!(execute_sql(&engine, "SELECT price / 0 FROM ledger WHERE id = 1").is_err());
    assert!(execute_sql(&engine, "SELECT price % 0 FROM ledger WHERE id = 1").is_err());
    assert!(execute_sql(&engine, "SELECT 10 % 0").is_err());
    // Checked i64::MIN % -1 == 0 without overflow.
    assert_eq!(
        query_rows(&engine, "SELECT (-9223372036854775808) % (-1)"),
        vec![vec![Value::Int64(0)]]
    );

    // 2. Implicit numeric coercion in predicates (pushdown-preserving float_col > 0 & dec_col = 20,
    //    plus row-eval fallback for int_col > 1.5 and int_col = float_col).
    let (rs, stats) = rizzdb_query::execute_sql_query_with_stats(
        &engine.begin_read_only(),
        "SELECT id FROM ledger WHERE rate > 0",
    )
    .unwrap();
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(2)]]);
    assert!(
        stats.plan.contains("idx_ledger_rate")
            || stats.plan.contains("TableScan")
            || stats.plan.contains("TableColumnsScan"),
        "expected physical plan for rate > 0, got {}",
        stats.plan
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM ledger WHERE price = 20"),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM ledger WHERE qty > 1.5 ORDER BY id"),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM ledger WHERE price = 10.5"),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM ledger WHERE qty > rate ORDER BY id"
        ),
        vec![
            vec![Value::Int64(1)],
            vec![Value::Int64(2)],
            vec![Value::Int64(3)],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM ledger WHERE qty > 1.5"),
        vec![vec![Value::Int64(2)]]
    );

    // 3. Mixed numeric types in CASE, COALESCE, and SUM.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, CASE WHEN id = 1 THEN qty ELSE price END FROM ledger WHERE id <= 2 ORDER BY id"
        ),
        vec![
            vec![Value::Int64(1), Value::decimal(200, 2).unwrap()],
            vec![Value::Int64(2), Value::decimal(2_000, 2).unwrap()],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, CASE WHEN id = 1 THEN qty ELSE rate END FROM ledger WHERE id <= 2 ORDER BY id"
        ),
        vec![
            vec![Value::Int64(1), Value::float(2.0)],
            vec![Value::Int64(2), Value::float(1.5)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT SUM(CASE WHEN id = 1 THEN qty ELSE price END) FROM ledger WHERE id <= 2"
        ),
        vec![vec![Value::decimal(2_200, 2).unwrap()]]
    );

    // 4. UPDATE with Int64 -> Float64, DECIMAL arithmetic, and %.
    execute_sql(
        &engine,
        "UPDATE ledger SET rate = 3, price = price + 1.50, qty = qty % 2 WHERE id = 2",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT qty, rate, price FROM ledger WHERE id = 2"),
        vec![vec![
            Value::Int64(1),
            Value::float(3.0),
            Value::decimal(2_150, 2).unwrap(),
        ]]
    );

    // 5. String concatenation || (NULL-propagating) and CONCAT (NULL-skipping), plus MOD.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, label || '-' || qty, CONCAT(label, '-', qty) FROM ledger ORDER BY id"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::text("alpha-2"),
                Value::text("alpha-2"),
            ],
            vec![
                Value::Int64(2),
                Value::text("beta-1"),
                Value::text("beta-1"),
            ],
            vec![Value::Int64(3), Value::Null, Value::text("-1")],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT 'a' || 'b' || 'c', MOD(17, 5), MOD(price, 4) FROM ledger WHERE id = 1"
        ),
        vec![vec![
            Value::text("abc"),
            Value::Int32(2),
            Value::decimal(250, 2).unwrap(),
        ]]
    );
    assert!(execute_sql(&engine, "SELECT 1 || 2").is_err());

    // 6. ROUND, FLOOR, CEIL / CEILING on Int64, Float64, and Decimal.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ROUND(DECIMAL '2.50'), ROUND(DECIMAL '-2.50'), ROUND(DECIMAL '123.456', 2),
                    ROUND(125, -1), ROUND(1.23456, 2), ROUND(1.23456::float8, 2), FLOOR(DECIMAL '-1.20'),
                    CEIL(DECIMAL '1.20'), CEILING(-1.2), CEILING((-1.2)::float8)"
        ),
        vec![vec![
            Value::decimal(3, 0).unwrap(),
            Value::decimal(-3, 0).unwrap(),
            Value::decimal(12_346, 2).unwrap(),
            Value::Int32(130),
            Value::decimal(123, 2).unwrap(),
            Value::float(1.23),
            Value::decimal(-2, 0).unwrap(),
            Value::decimal(2, 0).unwrap(),
            Value::decimal(-1, 0).unwrap(),
            Value::float(-1.0),
        ]]
    );

    // 7. CURRENT_TIMESTAMP, NOW(), CURRENT_DATE (consistent across rows in a statement),
    //    DATE_TRUNC, EXTRACT, DATE_PART, and Date <-> Timestamp CAST.
    let now_rows = query_rows(
        &engine,
        "SELECT CURRENT_TIMESTAMP, NOW(), CURRENT_DATE, CURRENT_TIMESTAMP(0) FROM ledger",
    );
    assert_eq!(now_rows.len(), 3);
    // Consistent across all rows and between CURRENT_TIMESTAMP and NOW().
    assert_eq!(now_rows[0][0], now_rows[1][0]);
    assert_eq!(now_rows[0][0], now_rows[2][0]);
    assert_eq!(now_rows[0][0], now_rows[0][1]);
    assert_eq!(now_rows[0][2], now_rows[2][2]);

    let dt_rows = query_rows(
        &engine,
        "SELECT DATE_TRUNC('month', ts),
                DATE_TRUNC('week', ts),
                DATE_TRUNC('hour', ts),
                DATE_TRUNC('year', d),
                EXTRACT(YEAR FROM ts),
                EXTRACT(MONTH FROM ts),
                EXTRACT(DAY FROM ts),
                EXTRACT(DOW FROM ts),
                EXTRACT(ISODOW FROM ts),
                EXTRACT(WEEK FROM ts),
                EXTRACT(HOUR FROM ts),
                DATE_PART('minute', ts),
                CAST(ts AS DATE),
                CAST(d AS TIMESTAMP)
         FROM ledger WHERE id = 1",
    );
    assert_eq!(
        dt_rows,
        vec![vec![
            Value::timestamp_micros(
                rizzdb_core::TimestampMicros::parse("2024-10-01T00:00:00")
                    .unwrap()
                    .micros()
            )
            .unwrap(),
            Value::timestamp_micros(
                rizzdb_core::TimestampMicros::parse("2024-09-30T00:00:00")
                    .unwrap()
                    .micros()
            )
            .unwrap(),
            Value::timestamp_micros(
                rizzdb_core::TimestampMicros::parse("2024-10-04T15:00:00")
                    .unwrap()
                    .micros()
            )
            .unwrap(),
            Value::timestamp_micros(
                rizzdb_core::TimestampMicros::parse("2024-01-01T00:00:00")
                    .unwrap()
                    .micros()
            )
            .unwrap(),
            Value::float(2024.0),
            Value::float(10.0),
            Value::float(4.0),
            Value::float(5.0),
            Value::float(5.0),
            Value::float(40.0),
            Value::float(15.0),
            Value::float(23.0),
            Value::date_ymd(2024, 10, 4).unwrap(),
            Value::timestamp_micros(
                rizzdb_core::TimestampMicros::parse("2024-10-04T00:00:00")
                    .unwrap()
                    .micros()
            )
            .unwrap(),
        ]]
    );
    // NULL propagation on DATE_TRUNC / EXTRACT / ROUND.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DATE_TRUNC('day', ts), EXTRACT(YEAR FROM ts), ROUND(price, NULL) FROM ledger WHERE id = 3"
        ),
        vec![vec![Value::Null, Value::Null, Value::Null]]
    );

    // 8. PreparedSql::describe infers accurate column types for the new operators/functions.
    let prep = rizzdb_query::prepare_sql(
        "SELECT label || '-x' AS s, price / 3 AS q, CURRENT_TIMESTAMP AS now_ts, CURRENT_DATE AS today, EXTRACT(YEAR FROM ts) AS yr FROM ledger",
    )
    .unwrap();
    let desc = prep.describe(&engine.begin_read_only()).unwrap();
    let cols = desc.columns.expect("SELECT columns");
    assert_eq!(cols[0].1, rizzdb_core::DataType::Text);
    assert_eq!(cols[1].1, rizzdb_core::DataType::decimal(38, 16).unwrap());
    assert_eq!(cols[2].1, rizzdb_core::DataType::Timestamptz);
    assert_eq!(cols[3].1, rizzdb_core::DataType::Date);
    assert_eq!(cols[4].1, rizzdb_core::DataType::Float64);
}

#[test]
fn decimal_predicates_stay_exact_across_select_update_delete_and_reopen() {
    use rizzdb_log::Vfs;
    use rizzdb_txn::RowStorage;

    for (storage, indexed) in [
        (RowStorage::Lsm, false),
        (RowStorage::Lsm, true),
        (RowStorage::Column, false),
        (RowStorage::Column, true),
    ] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0xDEC1_0001));
        let cfg = EngineConfig {
            row_storage: storage,
            ..Default::default()
        };
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();

        // 1. Bare fixed-point arithmetic and equality match exact decimal semantics.
        assert_eq!(
            query_rows(&engine, "SELECT 0.1 + 0.2 = 0.3, 1.25 * 2.40"),
            vec![vec![Value::Bool(true), Value::decimal(30_000, 4).unwrap(),]]
        );

        // 2. Ordinary decimal prices: `n + 0.20 = 0.30` selects and updates id=1.
        execute_sql(
            &engine,
            "CREATE TABLE prices (id BIGINT PRIMARY KEY, n DECIMAL(12, 2), hit BIGINT)",
        )
        .unwrap();
        if indexed {
            execute_sql(
                &engine,
                "CREATE INDEX idx_prices_n ON prices USING ORDERED (n ASC, id ASC)",
            )
            .unwrap();
            assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());
        }
        execute_sql(
            &engine,
            "INSERT INTO prices VALUES (1, 0.10, 0), (2, 0.20, 0), (3, NULL, 0)",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT n + 0.20 FROM prices WHERE id = 1"),
            vec![vec![Value::decimal(30, 2).unwrap()]]
        );
        let upd_prices = execute_sql(
            &engine,
            "UPDATE prices SET hit = 1 WHERE n + 0.20 = 0.30 RETURNING id",
        )
        .unwrap();
        let SqlResult::Query(rs) = upd_prices else {
            panic!("expected RETURNING result set");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(1)]]);
        // Finer-scale / IS NULL wrapped predicate routes safely without type error.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM prices WHERE (n >= 0.15) IS NULL ORDER BY id"
            ),
            vec![vec![Value::Int64(3)]]
        );

        // 3. Binary64 integer-precision boundary in cents (positive and negative):
        //    90071992547409.92 and .93 alias in f64, so SELECT/UPDATE/DELETE must stay exact
        //    across bare literals, explicit casts, and bound parameters.
        execute_sql(
            &engine,
            "CREATE TABLE bills (id BIGINT PRIMARY KEY, n DECIMAL(18, 2), hit BIGINT)",
        )
        .unwrap();
        if indexed {
            execute_sql(
                &engine,
                "CREATE INDEX idx_bills_n ON bills USING ORDERED (n ASC, id ASC)",
            )
            .unwrap();
            assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());
        }
        execute_sql(
            &engine,
            "INSERT INTO bills VALUES
                (1,  90071992547409.91, 0),
                (2,  90071992547409.92, 0),
                (3,  90071992547409.93, 0),
                (4, -90071992547409.91, 0),
                (5, -90071992547409.92, 0),
                (6, -90071992547409.93, 0)",
        )
        .unwrap();

        // Bare literal SELECT (positive and negative) + finer-scale non-matching literal.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM bills WHERE n = 90071992547409.92 ORDER BY id"
            ),
            vec![vec![Value::Int64(2)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM bills WHERE n = -90071992547409.92 ORDER BY id"
            ),
            vec![vec![Value::Int64(5)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM bills WHERE n = 90071992547409.925 ORDER BY id"
            ),
            Vec::<Vec<Value>>::new()
        );
        // Explicit cast SELECT.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM bills WHERE n = CAST('90071992547409.92' AS DECIMAL(18, 2)) ORDER BY id"
            ),
            vec![vec![Value::Int64(2)]]
        );
        // Bound parameter SELECT (exact scale and finer scale).
        let prep_sel =
            rizzdb_query::prepare_sql("SELECT id FROM bills WHERE n = $1 ORDER BY id").unwrap();
        let p_exact = prep_sel
            .execute(
                &engine,
                &[Value::decimal(9_007_199_254_740_992, 2).unwrap()],
            )
            .unwrap();
        let SqlResult::Query(rs) = p_exact else {
            panic!("expected query result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(2)]]);
        let p_finer = prep_sel
            .execute(
                &engine,
                &[Value::decimal(90_071_992_547_409_925, 3).unwrap()],
            )
            .unwrap();
        let SqlResult::Query(rs) = p_finer else {
            panic!("expected query result");
        };
        assert!(rs.to_rows().is_empty());

        // Bare literal UPDATE + RETURNING affects ONLY id=2 and id=5.
        let upd_pos = execute_sql(
            &engine,
            "UPDATE bills SET hit = 1 WHERE n = 90071992547409.92 RETURNING id",
        )
        .unwrap();
        let SqlResult::Query(rs) = upd_pos else {
            panic!("expected RETURNING result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(2)]]);
        let upd_neg = execute_sql(
            &engine,
            "UPDATE bills SET hit = 2 WHERE n = -90071992547409.92 RETURNING id",
        )
        .unwrap();
        let SqlResult::Query(rs) = upd_neg else {
            panic!("expected RETURNING result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(5)]]);
        assert_eq!(
            query_rows(&engine, "SELECT id, hit FROM bills ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(0)],
                vec![Value::Int64(2), Value::Int64(1)],
                vec![Value::Int64(3), Value::Int64(0)],
                vec![Value::Int64(4), Value::Int64(0)],
                vec![Value::Int64(5), Value::Int64(2)],
                vec![Value::Int64(6), Value::Int64(0)],
            ]
        );

        // Bare literal DELETE + RETURNING deletes ONLY id=2 and id=5 (id=3 and id=6 survive!).
        let del_pos = execute_sql(
            &engine,
            "DELETE FROM bills WHERE n = 90071992547409.92 RETURNING id",
        )
        .unwrap();
        let SqlResult::Query(rs) = del_pos else {
            panic!("expected RETURNING result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(2)]]);
        let del_neg = execute_sql(
            &engine,
            "DELETE FROM bills WHERE n = -90071992547409.92 RETURNING id",
        )
        .unwrap();
        let SqlResult::Query(rs) = del_neg else {
            panic!("expected RETURNING result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(5)]]);

        // Reopen engine and verify surviving exact rows.
        drop(engine);
        let reopened = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        assert_eq!(
            query_rows(&reopened, "SELECT id, n FROM bills ORDER BY id"),
            vec![
                vec![
                    Value::Int64(1),
                    Value::decimal(9_007_199_254_740_991, 2).unwrap()
                ],
                vec![
                    Value::Int64(3),
                    Value::decimal(9_007_199_254_740_993, 2).unwrap()
                ],
                vec![
                    Value::Int64(4),
                    Value::decimal(-9_007_199_254_740_991, 2).unwrap()
                ],
                vec![
                    Value::Int64(6),
                    Value::decimal(-9_007_199_254_740_993, 2).unwrap()
                ],
            ]
        );
    }
}

/// Validates POSIX regex error reporting (`Error::InvalidRegularExpression`), `IS [NOT] DISTINCT
/// FROM`, JSON integer array indexing (`->`/`->>`), `LTRIM`/`RTRIM`/`BTRIM`, and
/// `POSITION(sub IN str)` across both `row` and `column` storage.
#[test]
fn pg_regex_validation_distinct_json_array_and_string_scalars() {
    for storage in ["row", "column"] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(5151)),
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Lsm,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT, doc JSON) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO t VALUES
                (1, 10, '  hello  ', '[10, 20, 30]'::json),
                (2, NULL, 'xxabyy', '{"arr": [{"k": "first"}, {"k": "last"}]}'::json),
                (3, 20, 'aéb', '[null, "ok"]'::json)"#,
        )
        .unwrap();

        // 1. Malformed POSIX regexes must return InvalidRegularExpression (never TRUE).
        for bad in [
            "[unclosed",
            "[]",
            "(unclosed",
            "a)",
            "*a",
            "a**",
            "^*",
            r"abc\",
            "[z-a]",
        ] {
            let sql = format!("SELECT 'abc' ~ '{bad}'");
            let err = execute_sql(&engine, &sql).unwrap_err();
            assert!(
                matches!(err, Error::InvalidRegularExpression { .. }),
                "{storage}: expected InvalidRegularExpression for {bad:?}, got {err:?}"
            );
            let where_sql = format!("SELECT id FROM t WHERE s ~ '{bad}'");
            let err = execute_sql(&engine, &where_sql).unwrap_err();
            assert!(
                matches!(err, Error::InvalidRegularExpression { .. }),
                "{storage}: expected InvalidRegularExpression in WHERE for {bad:?}, got {err:?}"
            );
        }
        // Valid POSIX edge cases: leading `]` in character class and empty branch in alternation.
        assert_eq!(
            query_rows(&engine, "SELECT 'a' ~ '[]a]', 'b' ~ '[^]a]', 'xyz' ~ 'a|'"),
            vec![vec![
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true)
            ]]
        );

        // 2. IS [NOT] DISTINCT FROM (never returns NULL; coerces numeric types strictly).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT NULL IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL,
                        1 IS DISTINCT FROM NULL, 1 IS NOT DISTINCT FROM NULL,
                        1 IS DISTINCT FROM 1.0, 1 IS NOT DISTINCT FROM 2"
            ),
            vec![vec![
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
            ]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM t WHERE v IS DISTINCT FROM 10 ORDER BY id"
            ),
            vec![vec![Value::Int64(2)], vec![Value::Int64(3)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM t WHERE v IS NOT DISTINCT FROM NULL ORDER BY id"
            ),
            vec![vec![Value::Int64(2)]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT 1 IS DISTINCT FROM '1'"),
            vec![vec![Value::Bool(false)]]
        );
        assert!(execute_sql(&engine, "SELECT 1 IS DISTINCT FROM '1'::text").is_err());

        // 3. JSON integer array indexing (`->` / `->>`), including negative indices and chaining.
        assert_eq!(
            query_rows(
                &engine,
                r#"SELECT '[10,20,30]'::json ->> 1,
                          '[10,20,30]'::json ->> -1,
                          '[10,20,30]'::json -> 5,
                          '[null]'::json ->> 0,
                          ('[null]'::json -> 0) IS NULL,
                          '{"a":1}'::json ->> 0"#
            ),
            vec![vec![
                Value::text("20"),
                Value::text("30"),
                Value::Null,
                Value::Null,
                Value::Bool(false),
                Value::Null,
            ]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id, doc ->> 1, doc -> 'arr' -> -1 ->> 'k' FROM t ORDER BY id"
            ),
            vec![
                vec![Value::Int64(1), Value::text("20"), Value::Null],
                vec![Value::Int64(2), Value::Null, Value::text("last")],
                vec![Value::Int64(3), Value::text("ok"), Value::Null],
            ]
        );

        // 4. LTRIM, RTRIM, BTRIM (default trims ASCII space only, matching PostgreSQL 16).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT LTRIM('  hi  '), RTRIM('  hi  '), BTRIM('  hi  '),
                        LTRIM('xxabc', 'x'), RTRIM('abcxx', 'x'), BTRIM('xyabcyx', 'xy'),
                        LTRIM(NULL), LTRIM('abc', NULL)"
            ),
            vec![vec![
                Value::text("hi  "),
                Value::text("  hi"),
                Value::text("hi"),
                Value::text("abc"),
                Value::text("abc"),
                Value::text("abc"),
                Value::Null,
                Value::Null,
            ]]
        );
        // Default LTRIM/RTRIM does not strip tabs.
        assert_eq!(
            query_rows(&engine, "SELECT LTRIM(' \ta '), RTRIM(' a\t ')"),
            vec![vec![Value::text("\ta "), Value::text(" a\t")]]
        );

        // 5. POSITION(sub IN str) (1-based character index, UTF-8 aware, NULL propagating).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT POSITION('bc' IN 'abcd'),
                        POSITION('' IN 'abc'),
                        POSITION('' IN ''),
                        POSITION('z' IN 'abc'),
                        POSITION('é' IN 'aéb'),
                        POSITION(NULL IN 'abc'),
                        POSITION('a' IN NULL)"
            ),
            vec![vec![
                Value::Int64(2),
                Value::Int64(1),
                Value::Int64(1),
                Value::Int64(0),
                Value::Int64(2),
                Value::Null,
                Value::Null,
            ]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT id, POSITION('é' IN s) FROM t ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(0)],
                vec![Value::Int64(2), Value::Int64(0)],
                vec![Value::Int64(3), Value::Int64(2)],
            ]
        );
    }
}

#[test]
fn decimal_pg_division_scale_rounding_and_avg_exact() {
    use rizzdb_core::Error;
    use rizzdb_log::Vfs;
    use rizzdb_txn::RowStorage;

    let fmt = |v: &Value| v.format_text().unwrap_or_else(|| "NULL".to_owned());

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x4200_0001));
        let cfg = EngineConfig {
            row_storage: storage,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).unwrap();

        // 1. Division scale (PG select_div_scale) + Astra UPDATE sales SET total = (unit / 3) * 30000.
        execute_sql(
            &engine,
            "CREATE TABLE sales (id BIGINT PRIMARY KEY, unit NUMERIC(12, 2), total NUMERIC(14, 2))",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO sales VALUES \
                (1, 1.00, 0.00), \
                (2, 2.00, 0.00), \
                (3, 10.00, 0.00), \
                (4, 0.01, 0.00), \
                (5, 100.00, 0.00), \
                (6, 999.99, 0.00)",
        )
        .unwrap();
        execute_sql(&engine, "UPDATE sales SET total = (unit / 3) * 30000").unwrap();
        let totals = query_rows(&engine, "SELECT id, total FROM sales ORDER BY id");
        let got_totals: Vec<(i64, String)> = totals
            .iter()
            .map(|r| {
                let Value::Int64(id) = r[0] else {
                    panic!("expected id");
                };
                (id, fmt(&r[1]))
            })
            .collect();
        assert_eq!(
            got_totals,
            vec![
                (1, "10000.00".to_owned()),
                (2, "20000.00".to_owned()),
                (3, "100000.00".to_owned()),
                (4, "100.00".to_owned()),
                (5, "1000000.00".to_owned()),
                (6, "9999900.00".to_owned()),
            ],
            "storage={storage:?}"
        );

        let divs = query_rows(
            &engine,
            "SELECT 1.00 / 3, 10.00 / 3, 100000.00 / 3, 0.00 / 3",
        );
        assert_eq!(fmt(&divs[0][0]), "0.3333333333333333");
        assert_eq!(fmt(&divs[0][1]), "3.3333333333333333");
        assert_eq!(fmt(&divs[0][2]), "33333.3333333333333333");
        assert_eq!(fmt(&divs[0][3]), "0.0000000000000000");

        // 2. Half-away-from-zero scale rounding on INSERT, UPDATE, DEFAULT, and CAST;
        //    integer-digit overflow still returns NumericOverflow (SQLSTATE 22003).
        execute_sql(
            &engine,
            "CREATE TABLE rounded (id BIGINT PRIMARY KEY, amt NUMERIC(3, 2) DEFAULT 1.005)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO rounded (id) VALUES (1)").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO rounded VALUES (2, 1.005), (3, -1.005), (4, 0.005), (5, -0.005), (6, 1.0049999)",
        )
        .unwrap();
        execute_sql(&engine, "UPDATE rounded SET amt = 2.345 WHERE id = 6").unwrap();
        let rounded_rows = query_rows(&engine, "SELECT id, amt FROM rounded ORDER BY id");
        let got_rounded: Vec<String> = rounded_rows.iter().map(|r| fmt(&r[1])).collect();
        assert_eq!(
            got_rounded,
            vec!["1.01", "1.01", "-1.01", "0.01", "-0.01", "2.35"],
            "storage={storage:?}"
        );
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO rounded VALUES (7, 9.995)"),
            Err(Error::NumericOverflow)
        ));
        assert!(matches!(
            execute_sql(&engine, "UPDATE rounded SET amt = -9.995 WHERE id = 1"),
            Err(Error::NumericOverflow)
        ));
        let casts = query_rows(
            &engine,
            "SELECT CAST('1.005' AS NUMERIC(6, 2)), CAST('-1.005' AS NUMERIC(6, 2)), \
                    CAST(1.005e0 AS NUMERIC(6, 2)), CAST(1.005 AS NUMERIC(6, 2))",
        );
        assert_eq!(fmt(&casts[0][0]), "1.01");
        assert_eq!(fmt(&casts[0][1]), "-1.01");
        assert_eq!(fmt(&casts[0][2]), "1.01");
        assert_eq!(fmt(&casts[0][3]), "1.01");

        // Predicates stay strictly lossless (never round 1.005 to 1.01).
        assert_eq!(
            query_rows(&engine, "SELECT id FROM rounded WHERE amt = 1.005"),
            Vec::<Vec<Value>>::new()
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM rounded WHERE amt = 1.01 ORDER BY id"
            ),
            vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
        );

        // 3. Exact AVG(numeric) above 2^53, across plain, grouped, expression, DISTINCT, and empty paths.
        execute_sql(
            &engine,
            "CREATE TABLE big_avg (id BIGINT PRIMARY KEY, grp BIGINT, v NUMERIC(38, 2))",
        )
        .unwrap();
        let empty_rs = rizzdb_query::execute_sql_query(
            &engine.begin_read_only(),
            "SELECT AVG(v) FROM big_avg",
        )
        .unwrap();
        assert_eq!(
            empty_rs.columns()[0].1,
            rizzdb_core::DataType::decimal(38, 2).unwrap()
        );
        assert_eq!(empty_rs.to_rows(), vec![vec![Value::Null]]);

        execute_sql(
            &engine,
            "INSERT INTO big_avg VALUES \
                (1, 1, 9007199254740993.01), \
                (2, 1, 9007199254740993.01), \
                (3, 2, 0.01), \
                (4, 2, 0.02), \
                (5, 3, NULL)",
        )
        .unwrap();
        let plain_avg = query_rows(
            &engine,
            "SELECT AVG(v), AVG(v + 0), AVG(DISTINCT v) FROM big_avg WHERE grp = 1",
        );
        // `AVG(NUMERIC(38, 2))` has the scale `/` gives it: `max(2, 16)` places within the 36
        // integer digits of the input, so 2 (docs/internals/sql-and-types.md).
        assert_eq!(fmt(&plain_avg[0][0]), "9007199254740993.01");
        assert_eq!(fmt(&plain_avg[0][1]), "9007199254740993.01");
        assert_eq!(fmt(&plain_avg[0][2]), "9007199254740993.01");

        // Grouped AVG: one scale for every group, an all-NULL group.
        let grp_avg = query_rows(
            &engine,
            "SELECT grp, AVG(v) FROM big_avg GROUP BY grp ORDER BY grp",
        );
        assert_eq!(grp_avg.len(), 3);
        assert_eq!(fmt(&grp_avg[0][1]), "9007199254740993.01");
        assert_eq!(fmt(&grp_avg[1][1]), "0.02");
        let narrow = query_rows(
            &engine,
            "SELECT AVG(v::numeric(12, 2)) FROM big_avg WHERE grp = 2",
        );
        assert_eq!(fmt(&narrow[0][0]), "0.0150000000000000");
        assert_eq!(grp_avg[2][1], Value::Null);
    }
}

#[test]
fn pg_regress_scalar_string_math_and_composite_pk_compat() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(0)), EngineConfig::default()).unwrap();

        // Typed BOOL/TEXT literals, IS [NOT] UNKNOWN, and PG bool casts.
        let r = query_rows(
            &engine,
            "SELECT bool 'y', bool 'of', text 'ok', 'TrUe'::text::boolean, 2::boolean, \
             NULL IS UNKNOWN, true IS NOT UNKNOWN",
        );
        assert_eq!(
            r[0],
            vec![
                Value::Bool(true),
                Value::Bool(false),
                Value::text("ok"),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
            ]
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT bool 'yeah'"),
            Err(Error::InvalidValue { .. })
        ));

        // Float64 -> Int64 rounds half-to-even; Text -> Int64 overflow returns NumericOverflow.
        let rounded = query_rows(
            &engine,
            "SELECT CAST(1.4 AS DOUBLE PRECISION)::BIGINT, \
                    CAST(1.6 AS DOUBLE PRECISION)::BIGINT, \
                    CAST(-1.6 AS DOUBLE PRECISION)::BIGINT, \
                    CAST(2.5 AS DOUBLE PRECISION)::BIGINT",
        );
        assert_eq!(
            rounded[0],
            vec![
                Value::Int64(1),
                Value::Int64(2),
                Value::Int64(-2),
                Value::Int64(2),
            ]
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT CAST('9223372036854775808' AS BIGINT)"),
            Err(Error::NumericOverflow)
        ));

        // Standard SQL TRIM(... FROM ...), SUBSTRING(... FROM ... FOR ...), string & math helpers.
        let funcs = query_rows(
            &engine,
            "SELECT TRIM(LEADING 'x' FROM 'xxabxx'), \
                    TRIM(TRAILING 'x' FROM 'xxabxx'), \
                    SUBSTRING('abcdef' FROM 2 FOR 3), \
                    CHARACTER_LENGTH('žluť'), OCTET_LENGTH('žluť'), \
                    STRPOS('high', 'ig'), REPEAT('ab', 3), \
                    LEFT('ahoj', -1), RIGHT('ahoj', 2), REVERSE('abc'), \
                    REPLACE('aabb', 'a', 'x'), \
                    CONCAT(1, true, false), CONCAT_WS('#', 1, NULL, true, false), \
                    GREATEST(1, NULL, 5), LEAST(1, NULL, 5), \
                    SQRT(CAST(64.0 AS DOUBLE PRECISION)), \
                    POWER(CAST(2.0 AS DOUBLE PRECISION), CAST(10.0 AS DOUBLE PRECISION)), \
                    EXP(CAST(0.0 AS DOUBLE PRECISION)), LN(CAST(1.0 AS DOUBLE PRECISION))",
        );
        assert_eq!(funcs[0][0], Value::text("abxx"));
        assert_eq!(funcs[0][1], Value::text("xxab"));
        assert_eq!(funcs[0][2], Value::text("bcd"));
        assert_eq!(funcs[0][3], Value::Int64(4));
        assert_eq!(funcs[0][4], Value::Int64(6));
        assert_eq!(funcs[0][5], Value::Int64(2));
        assert_eq!(funcs[0][6], Value::text("ababab"));
        assert_eq!(funcs[0][7], Value::text("aho"));
        assert_eq!(funcs[0][8], Value::text("oj"));
        assert_eq!(funcs[0][9], Value::text("cba"));
        assert_eq!(funcs[0][10], Value::text("xxbb"));
        assert_eq!(funcs[0][11], Value::text("1tf"));
        assert_eq!(funcs[0][12], Value::text("1#t#f"));
        assert_eq!(funcs[0][13], Value::Int32(5));
        assert_eq!(funcs[0][14], Value::Int32(1));
        assert_eq!(funcs[0][15], Value::float(8.0));
        assert_eq!(funcs[0][16], Value::float(1024.0));
        assert_eq!(funcs[0][17], Value::float(1.0));
        assert_eq!(funcs[0][18], Value::float(0.0));

        assert!(matches!(
            execute_sql(&engine, "SELECT SQRT(CAST(-1.0 AS DOUBLE PRECISION))"),
            Err(Error::InvalidArgumentForPower { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "SELECT LN(CAST(0.0 AS DOUBLE PRECISION))"),
            Err(Error::InvalidArgumentForLogarithm)
        ));

        // Non-greedy regex quantifiers and default LIKE backslash escape + composite PK NOT NULL.
        let rx = query_rows(
            &engine,
            "SELECT 'foo/bar/baz' ~ '^([^/]+?)(?:/([^/]+?))(?:/([^/]+?))?$'",
        );
        assert_eq!(rx[0][0], Value::Bool(true));

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE comp_pk (a BIGINT, b BIGINT, s TEXT, PRIMARY KEY (a, b)) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO comp_pk VALUES (1, 1, 'h%wkeye'), (1, 2, 'h_wkeye'), (1, 3, 'hawkeye')",
        )
        .unwrap();
        assert!(matches!(
            execute_sql(&engine, "INSERT INTO comp_pk VALUES (NULL, 1, 'x')"),
            Err(Error::NullViolation { .. })
        ));
        let esc = query_rows(
            &engine,
            r"SELECT b, s FROM comp_pk WHERE s LIKE 'h\%wkeye' OR s LIKE 'h\_wkeye' ORDER BY b",
        );
        assert_eq!(
            esc,
            vec![
                vec![Value::Int64(1), Value::text("h%wkeye")],
                vec![Value::Int64(2), Value::text("h_wkeye")],
            ]
        );
    }
}

#[test]
fn inner_join_complex_on_expression_compat() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(0)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE seq_t (id BIGINT PRIMARY KEY, grp BIGINT, tag TEXT) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO seq_t VALUES \
             (0, 0, 'a'), (1, 1, 'b'), (2, 0, 'c'), (3, 1, 'd'), (4, 0, 'e'), (5, 1, 'f')",
        )
        .unwrap();

        // Plain scan with arithmetic residual predicate in INNER JOIN ON.
        let joined = query_rows(
            &engine,
            "SELECT a.id, b.id, a.grp \
             FROM seq_t a INNER JOIN seq_t b ON a.grp = b.grp AND b.id = a.id + 2 \
             ORDER BY a.id",
        );
        assert_eq!(
            joined,
            vec![
                vec![Value::Int64(0), Value::Int64(2), Value::Int64(0)],
                vec![Value::Int64(1), Value::Int64(3), Value::Int64(1)],
                vec![Value::Int64(2), Value::Int64(4), Value::Int64(0)],
                vec![Value::Int64(3), Value::Int64(5), Value::Int64(1)],
            ]
        );

        // Grouped aggregate over INNER JOIN with arithmetic ON predicate.
        let agg = query_rows(
            &engine,
            "SELECT a.grp, COUNT(*), SUM(b.id) \
             FROM seq_t a INNER JOIN seq_t b ON a.grp = b.grp AND b.id = a.id + 2 \
             GROUP BY a.grp ORDER BY a.grp",
        );
        assert_eq!(
            agg,
            vec![
                vec![Value::Int64(0), Value::Int64(2), Value::Int64(6)],
                vec![Value::Int64(1), Value::Int64(2), Value::Int64(8)],
            ]
        );
    }
}

#[test]
fn order_by_duplicate_projected_column_not_ambiguous() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(0)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, grp BIGINT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_items_grp_id ON items USING ORDERED (grp ASC, id ASC)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 1), (2, 1), (3, 1), (4, 2)",
        )
        .unwrap();

        // Duplicate projection on an already-sorted (identity-order) filtered scan.
        let plain = query_rows(
            &engine,
            "SELECT t0.id, t0.id FROM items t0 WHERE t0.grp = 1 ORDER BY t0.id ASC LIMIT 12",
        );
        assert_eq!(
            plain,
            vec![
                vec![Value::Int64(1), Value::Int64(1)],
                vec![Value::Int64(2), Value::Int64(2)],
                vec![Value::Int64(3), Value::Int64(3)],
            ]
        );

        let grouped = query_rows(
            &engine,
            "SELECT t0.grp, t0.grp, COUNT(*) FROM items t0 GROUP BY t0.grp ORDER BY t0.grp ASC",
        );
        assert_eq!(
            grouped,
            vec![
                vec![Value::Int64(1), Value::Int64(1), Value::Int64(3)],
                vec![Value::Int64(2), Value::Int64(2), Value::Int64(1)],
            ]
        );
    }
}

#[test]
fn pk_alias_order_correlated_derived_union_dedup_and_bytea_literals() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(0)), EngineConfig::default()).unwrap();

        // 1. PK-range fast path must not bypass ORDER BY when the identifier names an output alias.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE t_alias (id BIGINT PRIMARY KEY, v BIGINT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t_alias VALUES (1, 30), (2, 20), (3, 10)",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT v AS id FROM t_alias WHERE id >= 1 ORDER BY id LIMIT 1"
            ),
            vec![vec![Value::Int64(10)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT v AS id FROM t_alias WHERE id >= 1 AND id < 3 ORDER BY id LIMIT 1 OFFSET 1"
            ),
            vec![vec![Value::Int64(30)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT v AS id FROM t_alias WHERE id >= 1 ORDER BY id DESC LIMIT 1"
            ),
            vec![vec![Value::Int64(30)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT v AS id FROM t_alias WHERE id >= 1 ORDER BY t_alias.id LIMIT 1"
            ),
            vec![vec![Value::Int64(30)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id AS id, v FROM t_alias WHERE id >= 1 ORDER BY id LIMIT 1"
            ),
            vec![vec![Value::Int64(1), Value::Int64(30)]],
            "storage={storage}"
        );

        // 2. Correlated subquery scoping must not capture inner derived-table or local-CTE columns.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE co (id BIGINT PRIMARY KEY, k BIGINT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO co VALUES (5, 10), (6, 20)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT (SELECT count(*) FROM (SELECT 1 AS id) d WHERE id = 1) FROM co WHERE id = 5"
            ),
            vec![vec![Value::Int64(1)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id, (SELECT count(*) FROM (SELECT 1 AS id, 10 AS m) d WHERE id = 1 AND m = co.k) \
                 FROM co ORDER BY id"
            ),
            vec![
                vec![Value::Int64(5), Value::Int64(1)],
                vec![Value::Int64(6), Value::Int64(0)],
            ],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT (WITH d(id) AS (SELECT 1) SELECT count(*) FROM d WHERE id = 1) \
                 FROM co WHERE id = 5"
            ),
            vec![vec![Value::Int64(1)]],
            "storage={storage}"
        );

        // 3. UNION deduplication after type unification, mixed-scale DISTINCT, and numeric ORDER BY.
        let u1 = query_rows(&engine, "SELECT 1 UNION SELECT 1.0");
        assert_eq!(u1.len(), 1, "storage={storage} rows={u1:?}");
        assert_eq!(u1[0][0].format_text().as_deref(), Some("1.0"));

        let u2 = query_rows(&engine, "SELECT 1.0 UNION SELECT 1.00");
        assert_eq!(u2.len(), 1, "storage={storage} rows={u2:?}");

        let u3 = query_rows(&engine, "SELECT 1 UNION ALL SELECT 1 UNION SELECT 1.0");
        assert_eq!(u3.len(), 1, "storage={storage} rows={u3:?}");

        let u4 = query_rows(&engine, "SELECT 1 UNION SELECT 1.0 UNION ALL SELECT 1");
        assert_eq!(u4.len(), 2, "storage={storage} rows={u4:?}");

        let dist = query_rows(
            &engine,
            "SELECT DISTINCT x FROM (SELECT 1.0 AS x UNION ALL SELECT 1.00 AS x) t",
        );
        assert_eq!(dist.len(), 1, "storage={storage} rows={dist:?}");

        let ordered = query_rows(
            &engine,
            "SELECT x FROM (SELECT 2.0 AS x UNION ALL SELECT 1.00 AS x UNION ALL SELECT 1.500 AS x) t \
             ORDER BY x ASC",
        );
        let ordered_txt: Vec<Option<String>> = ordered.iter().map(|r| r[0].format_text()).collect();
        assert_eq!(
            ordered_txt,
            vec![
                Some("1.000".into()),
                Some("1.500".into()),
                Some("2.000".into())
            ],
            "storage={storage}"
        );

        // 4. PostgreSQL bytea hex and escape literal decoding + equality with binary parameter.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE t_bytea (id BIGINT PRIMARY KEY, b BYTEA) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t_bytea VALUES (1, '\\xdead00ff'::bytea), (2, 'a\\\\b\\000c'::bytea)",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id, octet_length(b) FROM t_bytea ORDER BY id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(4)],
                vec![Value::Int64(2), Value::Int64(5)],
            ],
            "storage={storage}"
        );
        let ro = engine.begin_read_only();
        let stmt = rizzdb_query::prepare_sql("SELECT id FROM t_bytea WHERE b = $1").unwrap();
        let matched = stmt
            .query(&ro, &[Value::bytes(vec![0xde, 0xad, 0x00, 0xff])])
            .unwrap()
            .to_rows();
        assert_eq!(matched, vec![vec![Value::Int64(1)]], "storage={storage}");
        let escaped = stmt
            .query(&ro, &[Value::bytes(vec![b'a', b'\\', b'b', 0, b'c'])])
            .unwrap()
            .to_rows();
        assert_eq!(escaped, vec![vec![Value::Int64(2)]], "storage={storage}");

        for bad in ["SELECT '\\xzz'::bytea", "SELECT '\\x1'::bytea"] {
            assert!(
                matches!(
                    execute_sql(&engine, bad),
                    Err(Error::InvalidParameterValue { .. })
                ),
                "expected InvalidParameterValue (22023) for {bad} on storage={storage}"
            );
        }
        assert!(
            matches!(
                execute_sql(&engine, "SELECT '\\q'::bytea"),
                Err(Error::InvalidValue { .. })
            ),
            "expected InvalidValue (22P02) for escape error on storage={storage}"
        );
    }
}

#[test]
fn pg_semantic_parity_arrays_json_precision_special_floats_and_query_edge_cases() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(6301));
        let cfg = EngineConfig {
            row_storage: if storage == "column" {
                rizzdb_txn::RowStorage::Column
            } else {
                rizzdb_txn::RowStorage::Lsm
            },
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).unwrap();

        // 1. Structured PG ARRAYs: commas, quotes, backslashes, NULL vs "NULL", 3VL ANY/ALL, typed comparison.
        assert_eq!(
            query_rows(
                &engine,
                r#"SELECT
                    (ARRAY['a,b','c'])[1],
                    (ARRAY['a,b','c'])[2],
                    (ARRAY['a', NULL, 'NULL'])[2],
                    (ARRAY['a', NULL, 'NULL'])[3],
                    (ARRAY['a"b', 'c\d'])[1],
                    (ARRAY['a"b', 'c\d'])[2]"#
            ),
            vec![vec![
                Value::text("a,b"),
                Value::text("c"),
                Value::Null,
                Value::text("NULL"),
                Value::text("a\"b"),
                Value::text("c\\d"),
            ]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT
                    array_to_string(ARRAY['a,b','c'], '|'),
                    array_to_string(ARRAY['a', NULL, 'b'], ','),
                    array_to_string(ARRAY['a', NULL, 'b'], ',', 'N')"
            ),
            vec![vec![
                Value::text("a,b|c"),
                Value::text("a,b"),
                Value::text("a,N,b"),
            ]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                r#"SELECT
                    'a' = ANY('{"a,b",c}'::text[]),
                    'a,b' = ANY(ARRAY['a,b','c']),
                    2 <> ALL('{1,NULL}'::int[]),
                    1 <> ALL('{1,NULL}'::int[]),
                    2 = ANY('{1,NULL}'::int[]),
                    1 = ANY('{1,NULL}'::int[]),
                    10 = ANY('{010}'::int[]),
                    5 < ALL('{6,7}'::int[]),
                    NULL = ANY('{}'::int[]),
                    NULL <> ALL('{}'::int[])"#
            ),
            vec![vec![
                Value::Bool(false),
                Value::Bool(true),
                Value::Null,
                Value::Bool(false),
                Value::Null,
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(true),
            ]],
            "storage={storage}"
        );

        // 2. Scientific-notation NUMERIC literals (`1e-1 + 2e-1 = 3e-1` exact).
        assert_eq!(
            query_rows(&engine, "SELECT 1e-1 + 2e-1 = 3e-1, 1e-1 + 2e-1"),
            vec![vec![Value::Bool(true), Value::decimal(3, 1).unwrap(),]],
            "storage={storage}"
        );

        // 3. Untyped string literals for BYTEA, JSON (exact number precision), and FLOAT8 (NaN/±Infinity).
        execute_sql(
            &engine,
            "CREATE TABLE jby (id BIGINT PRIMARY KEY, b BYTEA, j JSON, f DOUBLE)",
        )
        .unwrap();
        execute_sql(&engine, r"INSERT INTO jby (id, b) VALUES (1, '\xdead00ff')").unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO jby (id, j) VALUES (2, '{"a":1,"b":12345678901234567890123,"d":0.10}')"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO jby (id, f) VALUES (3, 'NaN'), (4, 'Infinity'), (5, '-Infinity')",
        )
        .unwrap();

        assert_eq!(
            query_rows(&engine, "SELECT octet_length(b) FROM jby WHERE id = 1"),
            vec![vec![Value::Int64(4)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT j->>'b', j->>'d' FROM jby WHERE id = 2"),
            vec![vec![
                Value::text("12345678901234567890123"),
                Value::text("0.10"),
            ]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                r#"SELECT ('{"n": 1.50}'::jsonb ->> 'n')::numeric + 1"#
            ),
            // A bare `::numeric` of text has 16 places (docs/internals/sql-and-types.md).
            vec![vec![Value::decimal(25_000_000_000_000_000, 16).unwrap()]],
            "storage={storage}"
        );

        // Special float8 comparisons, ordering (-Infinity < Infinity < NaN), and round_ties_even.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT
                    'NaN'::float8 = 'NaN'::float8,
                    'NaN'::float8 > 1e308,
                    'Infinity'::float8 > 1,
                    '-Infinity'::float8 < -1e308,
                    1 < 'NaN'::float8"
            ),
            vec![vec![
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
            ]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM jby WHERE f IS NOT NULL ORDER BY f ASC"
            ),
            vec![
                vec![Value::Int64(5)],
                vec![Value::Int64(4)],
                vec![Value::Int64(3)],
            ],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT round(2.5), round(-2.5), round(2.5::float8), round(0.5::float8), round(3.5::float8)"
            ),
            vec![vec![
                Value::decimal(3, 0).unwrap(),
                Value::decimal(-3, 0).unwrap(),
                Value::float(2.0),
                Value::float(0.0),
                Value::float(4.0),
            ]],
            "storage={storage}"
        );
        assert!(matches!(
            execute_sql(&engine, "SELECT 1e308 * 10.0"),
            Err(Error::NumericOverflow)
        ));

        // 4. SUM(int) is int8: a total past i64 overflows (subquery and real table).
        assert!(
            matches!(
                execute_sql(
                    &engine,
                    "SELECT sum(x) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 1) t"
                ),
                Err(Error::NumericOverflow)
            ),
            "storage={storage}"
        );
        execute_sql(
            &engine,
            "CREATE TABLE bigs (id BIGINT PRIMARY KEY, x BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO bigs VALUES (1, 9223372036854775807), (2, 1)",
        )
        .unwrap();
        assert!(
            matches!(
                execute_sql(&engine, "SELECT sum(x) FROM bigs"),
                Err(Error::NumericOverflow)
            ),
            "storage={storage}"
        );

        // 5. Timestamp space separator, date-only timestamp cast, and Date vs Timestamp comparison.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT
                    '2024-01-01 10:00:00'::timestamp::text,
                    '2024-01-01 10:00:00'::timestamp || '',
                    '2024-01-01'::date < '2024-01-01 00:00:01'::timestamp,
                    '2024-01-31'::timestamp::date"
            ),
            vec![vec![
                Value::text("2024-01-01 10:00:00"),
                Value::text("2024-01-01 10:00:00"),
                Value::Bool(true),
                Value::Date(rizzdb_core::Date::from_ymd(2024, 1, 31).unwrap()),
            ]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT ' 42 '::int, '+7'::int, '0x10'::int"),
            vec![vec![Value::Int32(42), Value::Int32(7), Value::Int32(16)]],
            "storage={storage}"
        );

        // 6. Query edge cases: DISTINCT ORDER BY 42P10, GROUP BY alias, t.*, short INSERT VALUES.
        execute_sql(
            &engine,
            "CREATE TABLE qe (id BIGINT PRIMARY KEY, a BIGINT DEFAULT 99, b TEXT DEFAULT 'def')",
        )
        .unwrap();
        // Short INSERT pads omitted trailing columns with DEFAULTs / NULL; ragged multi-row VALUES
        // lists with mismatched tuple lengths are rejected like PostgreSQL (42601).
        assert!(execute_sql(&engine, "INSERT INTO qe VALUES (1), (2, 10)").is_err());
        execute_sql(&engine, "INSERT INTO qe VALUES (1)").unwrap();
        execute_sql(&engine, "INSERT INTO qe VALUES (2, 10)").unwrap();
        execute_sql(&engine, "INSERT INTO qe VALUES (3, 10, 'x')").unwrap();
        // Explicit column list with mismatched arity still errors.
        assert!(execute_sql(&engine, "INSERT INTO qe (id, a) VALUES (4)").is_err());
        assert_eq!(
            query_rows(&engine, "SELECT id, a, b FROM qe ORDER BY id"),
            vec![
                vec![Value::Int64(1), Value::Int64(99), Value::text("def")],
                vec![Value::Int64(2), Value::Int64(10), Value::text("def")],
                vec![Value::Int64(3), Value::Int64(10), Value::text("x")],
            ],
            "storage={storage}"
        );

        // GROUP BY output alias.
        assert_eq!(
            query_rows(&engine, "SELECT a AS z FROM qe GROUP BY z ORDER BY z"),
            vec![vec![Value::Int64(10)], vec![Value::Int64(99)]],
            "storage={storage}"
        );

        // SELECT DISTINCT ... ORDER BY non-projected column must fail.
        assert!(matches!(
            execute_sql(&engine, "SELECT DISTINCT a FROM qe ORDER BY id"),
            Err(Error::InvalidQuery { .. })
        ));
        assert!(matches!(
            execute_sql(&engine, "SELECT DISTINCT a + 1 FROM qe ORDER BY id"),
            Err(Error::InvalidQuery { .. })
        ));
        // Valid SELECT DISTINCT ... ORDER BY projected column succeeds.
        assert_eq!(
            query_rows(&engine, "SELECT DISTINCT a FROM qe ORDER BY a"),
            vec![vec![Value::Int64(10)], vec![Value::Int64(99)]],
            "storage={storage}"
        );

        // Qualified wildcard `t.*` on derived tables and joined tables.
        assert_eq!(
            query_rows(&engine, "SELECT t.* FROM (SELECT 1 AS a, 2 AS b) t"),
            vec![vec![Value::Int32(1), Value::Int32(2)]],
            "storage={storage}"
        );
        assert_eq!(
            query_rows(&engine, "SELECT q.* FROM qe q WHERE q.id = 2"),
            vec![vec![Value::Int64(2), Value::Int64(10), Value::text("def")]],
            "storage={storage}"
        );
    }
}

#[test]
fn dos_bounds_vec_expr_regex_cte_ast_like_and_memory() {
    use rizzdb_query::QueryMemoryPool;

    let engine = Engine::create(Arc::new(SimVfs::new(0x3D6)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO t VALUES (1, 10)").unwrap();

    // 1. vec_expr::compile_expr_hint must compile 60-op chain with unsupported leaf in O(N),
    //    never 2^N.
    let mut chain = String::from("SELECT CAST(1 AS INT)");
    for _ in 0..60 {
        chain.push_str(" + 1");
    }
    chain.push_str(" FROM t");
    assert_eq!(query_rows(&engine, &chain), vec![vec![Value::Int32(61)]]);

    // Nested CASE must also compile in O(N) without exponential re-traversal.
    let mut nested_case = String::from("x");
    for _ in 0..30 {
        nested_case = format!("CASE WHEN x < 0 THEN NULL ELSE {nested_case} END");
    }
    assert_eq!(
        query_rows(&engine, &format!("SELECT {nested_case} FROM t")),
        vec![vec![Value::Int64(10)]]
    );

    // 2. Regex nested quantifiers over empty subexpressions fold/terminate immediately.
    assert_eq!(
        query_rows(&engine, "SELECT 'a' ~ '(((((){1024}){1024}){1024}){1024})'"),
        vec![vec![Value::Bool(true)]]
    );
    // Non-empty excessive compile expansion is rejected with InvalidRegularExpression.
    assert!(matches!(
        execute_sql(&engine, "SELECT 'a' ~ '((a|b){64}){64}'"),
        Err(Error::InvalidRegularExpression { .. })
    ));

    // 3. Chained WITH CTEs + SELECT * cannot amplify columns to 2^N in describe or execute.
    let mut cte_sql = String::from("WITH c0 AS (SELECT 1 a, 2 b)");
    for i in 1..=20 {
        cte_sql.push_str(&format!(
            ", c{i} AS (SELECT * FROM c{} x, c{} y)",
            i - 1,
            i - 1
        ));
    }
    cte_sql.push_str(" SELECT * FROM c20");
    let prep = rizzdb_query::prepare_sql(&cte_sql).unwrap();
    assert!(matches!(
        prep.describe(&engine.begin_read_only()),
        Err(Error::InvalidQuery { .. })
    ));
    assert!(matches!(
        execute_sql(&engine, &cte_sql),
        Err(Error::InvalidQuery { .. })
    ));

    // 4. Nested local operator chains hit cumulative MAX_TREE_DEPTH instead of stack-overflowing.
    let mut deep = String::from("1");
    for _ in 0..20 {
        deep = format!("({deep}){}", "::int".repeat(32));
    }
    assert!(matches!(
        execute_sql(&engine, &format!("SELECT {deep}")),
        Err(Error::InvalidQuery { .. })
    ));

    // 5. QueryMemoryPool metering catches CONCAT_WS, ARRAY[...], SELECT-no-FROM, GENERATE_SERIES,
    //    UNION ALL, and correlated subqueries.
    let pool = QueryMemoryPool::new(512 * 1024);
    let run_metered = |sql: &str| {
        let st = pool.statement();
        rizzdb_query::execute_sql_with(&engine, sql, &st)
    };
    let big_args = (0..12)
        .map(|_| "REPEAT('a', 100000)")
        .collect::<Vec<_>>()
        .join(", ");
    assert!(matches!(
        run_metered(&format!("SELECT CONCAT_WS(',', {big_args})")),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        run_metered(&format!("SELECT ARRAY[{big_args}]")),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        run_metered(&format!("SELECT {big_args}")),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        // 500,000 eight-byte values: about 4 MiB against the 512 KiB pool.
        run_metered("SELECT * FROM generate_series(1, 500000)"),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    execute_sql(&engine, "CREATE TABLE t2 (id BIGINT PRIMARY KEY)").unwrap();
    for i in 1..=20 {
        execute_sql(&engine, &format!("INSERT INTO t2 VALUES ({i})")).unwrap();
    }
    let corr_res =
        run_metered("SELECT (SELECT REPEAT('a', 100000) FROM t2 b WHERE b.id = a.id) FROM t2 a");
    assert!(
        matches!(corr_res, Err(Error::MemoryBudgetExceeded { .. })),
        "expected MemoryBudgetExceeded for correlated subquery, got {corr_res:?}"
    );

    // 6. Linear-time UNION deduplication across many branches preserves SQL precedence.
    let mut union_sql = String::from("SELECT 1 AS v");
    for i in 2..=60 {
        union_sql.push_str(&format!(" UNION SELECT {i}"));
    }
    union_sql.push_str(" UNION ALL SELECT 1");
    assert_eq!(query_rows(&engine, &union_sql).len(), 61);
}

#[test]
fn sql_semantics_hardening_regression() {
    use rizzdb_query::{QueryMemoryPool, execute_sql, execute_sql_query};

    let engine = Engine::create(Arc::new(SimVfs::new(0x9938)), EngineConfig::default()).unwrap();

    // 1. Canonical LIMIT/OFFSET expression lowering across embedded query(), subqueries, and DML.
    execute_sql(
        &engine,
        "CREATE TABLE nums (id BIGINT PRIMARY KEY, v BIGINT, d DECIMAL(10, 2), s TEXT)",
    )
    .unwrap();
    for i in 1..=5 {
        execute_sql(
            &engine,
            &format!("INSERT INTO nums VALUES ({i}, {i}, {i}.00, 'n{i}')"),
        )
        .unwrap();
    }
    {
        let r = engine.begin_read_only();
        let rs = execute_sql_query(
            &r,
            "SELECT id FROM nums ORDER BY id LIMIT 1 + 1 OFFSET 1 + 0",
        )
        .unwrap();
        assert_eq!(
            rs.to_rows(),
            vec![vec![Value::Int64(2)], vec![Value::Int64(3)]]
        );
    }
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM nums WHERE id IN (SELECT id FROM nums ORDER BY id LIMIT 1 + 1) ORDER BY id"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT EXISTS (SELECT 1 FROM nums OFFSET 10 + 1)"),
        vec![vec![Value::Bool(false)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT (SELECT id FROM nums ORDER BY id DESC LIMIT 1 + 0)"
        ),
        vec![vec![Value::Int64(5)]]
    );
    execute_sql(&engine, "CREATE TABLE del_t (id BIGINT PRIMARY KEY)").unwrap();
    for i in 1..=4 {
        execute_sql(&engine, &format!("INSERT INTO del_t VALUES ({i})")).unwrap();
    }
    execute_sql(
        &engine,
        "DELETE FROM del_t WHERE id IN (SELECT id FROM del_t ORDER BY id LIMIT 1 + 1)",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id FROM del_t ORDER BY id"),
        vec![vec![Value::Int64(3)], vec![Value::Int64(4)]]
    );

    // 2. Correlated subquery & UNION type reconciliation (no panic on mixed/incompatible types).
    let mixed_corr = query_rows(
        &engine,
        "SELECT id, (SELECT CASE WHEN nums.id = 1 THEN 1 ELSE 1.50 END) AS val \
         FROM nums WHERE id <= 2 ORDER BY id",
    );
    assert_eq!(mixed_corr.len(), 2);
    assert_eq!(mixed_corr[0][1].format_text().as_deref(), Some("1.00"));
    assert_eq!(mixed_corr[1][1].format_text().as_deref(), Some("1.50"));

    let incompat_corr = execute_sql(
        &engine,
        "SELECT id, (SELECT CASE WHEN nums.id = 1 THEN 1 ELSE 'abc' END) FROM nums WHERE id <= 2",
    );
    assert!(
        incompat_corr.is_err(),
        "incompatible correlated output types must error, not panic"
    );

    let big_union = query_rows(
        &engine,
        "SELECT 9223372036854775807 AS v UNION ALL SELECT 0.01 ORDER BY v",
    );
    assert_eq!(big_union.len(), 2);
    assert_eq!(big_union[0][0].format_text().as_deref(), Some("0.01"));
    assert_eq!(
        big_union[1][0].format_text().as_deref(),
        Some("9223372036854775807.00")
    );

    let overflow_union = execute_sql(
        &engine,
        "SELECT 9223372036854775807 AS v UNION ALL SELECT 0.000000000000000000001",
    );
    assert!(
        matches!(
            overflow_union,
            Err(Error::NumericOverflow | Error::InvalidValue { .. })
        ),
        "expected overflow error on impossible UNION decimal scale, got {overflow_union:?}"
    );

    // 3. Canonical numeric equivalence in GROUP BY, DISTINCT, COUNT/SUM/AVG(DISTINCT), and IN.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT CASE WHEN id = 1 THEN 1 ELSE 1.00 END AS k, COUNT(*) \
             FROM nums WHERE id <= 2 GROUP BY k"
        )
        .len(),
        1
    );
    let agg_distinct = query_rows(
        &engine,
        "SELECT COUNT(DISTINCT CASE WHEN id = 1 THEN 1 ELSE 1.00 END), \
                SUM(DISTINCT CASE WHEN id = 1 THEN 1 ELSE 1.00 END), \
                AVG(DISTINCT CASE WHEN id = 1 THEN 1 ELSE 1.00 END) \
         FROM nums WHERE id <= 2",
    );
    assert_eq!(agg_distinct[0][0], Value::Int64(1));
    assert_eq!(agg_distinct[0][1].format_text().as_deref(), Some("1.00"));
    assert_eq!(
        agg_distinct[0][2].format_text().as_deref(),
        Some("1.0000000000000000")
    );

    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT CASE WHEN id = 1 THEN 1 ELSE 1.0 END FROM nums WHERE id <= 2"
        )
        .len(),
        1
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM nums WHERE d IN (SELECT v FROM nums WHERE id IN (2, 4)) ORDER BY id"
        ),
        vec![vec![Value::Int64(2)], vec![Value::Int64(4)]]
    );

    // 4. Real STRING_AGG and STRING_AGG(DISTINCT ...), plus clause rejection and budget check.
    execute_sql(
        &engine,
        "CREATE TABLE tags (id BIGINT PRIMARY KEY, grp BIGINT, tag TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO tags VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 1, 'a'), (4, 1, NULL), \
         (5, 2, NULL), (6, 3, 'x')",
    )
    .unwrap();
    let sa_rows = query_rows(
        &engine,
        "SELECT grp, STRING_AGG(tag, ','), STRING_AGG(DISTINCT tag, '|') \
         FROM tags GROUP BY grp ORDER BY grp",
    );
    assert_eq!(sa_rows.len(), 3);
    assert_eq!(sa_rows[0][1], Value::text("a,b,a"));
    assert_eq!(sa_rows[0][2], Value::text("a|b"));
    assert_eq!(sa_rows[1][1], Value::Null);
    assert_eq!(sa_rows[1][2], Value::Null);
    assert_eq!(sa_rows[2][1], Value::text("x"));
    assert_eq!(
        query_rows(
            &engine,
            "SELECT STRING_AGG(tag, NULL) FROM tags WHERE grp = 1"
        ),
        vec![vec![Value::text("aba")]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT STRING_AGG(tag, ',') FROM tags WHERE grp = 999"
        ),
        vec![vec![Value::Null]]
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT id FROM tags WHERE STRING_AGG(tag, ',') = 'a'"
        )
        .is_err(),
        "STRING_AGG must be rejected in WHERE"
    );
    let pool = QueryMemoryPool::new(256 * 1024);
    assert!(matches!(
        {
            let st = pool.statement();
            rizzdb_query::execute_sql_with(
                &engine,
                "SELECT STRING_AGG(REPEAT('z', 50000), ',') FROM generate_series(1, 20)",
                &st,
            )
        },
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    // 5. ARRAY(SELECT ...) and ARRAY_UPPER.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ARRAY(SELECT id FROM nums ORDER BY id LIMIT 1 + 2)"
        ),
        vec![vec![Value::Array(
            rizzdb_core::ArrayVal::parse_pg_text(rizzdb_core::ArrayElemType::Int64, "{1,2,3}")
                .unwrap()
        )]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ARRAY(SELECT tag FROM tags WHERE grp = 1 ORDER BY id)"
        ),
        vec![vec![Value::Array(
            rizzdb_core::ArrayVal::parse_pg_text(rizzdb_core::ArrayElemType::Text, "{a,b,a,NULL}")
                .unwrap()
        )]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT ARRAY(SELECT id FROM nums WHERE id < 0)"),
        vec![vec![Value::Array(rizzdb_core::ArrayVal::empty(
            rizzdb_core::ArrayElemType::Int64
        ))]]
    );
    assert!(execute_sql(&engine, "SELECT ARRAY(SELECT id, v FROM nums)").is_err());
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ARRAY_UPPER('{}', 1), ARRAY_UPPER('{1,2,3}', 1), \
                    ARRAY_UPPER('{1,2,3}', 2), ARRAY_UPPER('{1,2,3}', 0)"
        ),
        vec![vec![Value::Null, Value::Int32(3), Value::Null, Value::Null]]
    );

    // 6. WITH ORDINALITY and column aliases on table functions and derived tables.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT val, ord FROM generate_series(10, 30, 10) WITH ORDINALITY AS g(val, ord) ORDER BY ord"
        ),
        vec![
            vec![Value::Int32(10), Value::Int64(1)],
            vec![Value::Int32(20), Value::Int64(2)],
            vec![Value::Int32(30), Value::Int64(3)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT g.val, g.ordinality FROM generate_series(5, 6) WITH ORDINALITY AS g(val) ORDER BY g.ordinality"
        ),
        vec![
            vec![Value::Int32(5), Value::Int64(1)],
            vec![Value::Int32(6), Value::Int64(2)],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT a, b FROM (SELECT 10, 20) AS d(a, b)"),
        vec![vec![Value::Int32(10), Value::Int32(20)]]
    );
    assert!(execute_sql(&engine, "SELECT * FROM generate_series(1, 2) AS g(a, b)").is_err());

    // 7. Correlated subqueries: WHERE-first & CASE short-circuiting, correlated IN/ARRAY,
    //    ORDER BY alias precedence, and full clause outer substitution.
    execute_sql(
        &engine,
        "CREATE TABLE parents (id BIGINT PRIMARY KEY, val BIGINT, active BOOL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO parents VALUES (1, 100, TRUE), (2, 10, FALSE), (3, 50, TRUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE children (cid BIGINT PRIMARY KEY, pid BIGINT, x BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO children VALUES (1, 1, 100), (2, 2, 1), (3, 2, 2), (4, 3, 50), (5, 3, 60)",
    )
    .unwrap();
    // Row 2 has 2 matching children, but WHERE filters it out (both uncorrelated and correlated).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id, (SELECT c.x FROM children c WHERE c.pid = p.id) \
             FROM parents p WHERE p.id = 1 AND EXISTS (SELECT 1 FROM children c WHERE c.pid = p.id)"
        ),
        vec![vec![Value::Int64(1), Value::Int64(100)]]
    );
    // CASE short-circuits on row 2 (active = FALSE) and row 3 (id = 3) so multi-row subquery never runs.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id, \
                    CASE WHEN p.id = 1 THEN (SELECT c.x FROM children c WHERE c.pid = p.id) ELSE -1 END \
             FROM parents p ORDER BY p.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Int64(-1)],
            vec![Value::Int64(3), Value::Int64(-1)],
        ]
    );
    // A branch whose condition is itself a correlated subquery, and the operand form of CASE:
    // the multi-row subquery still runs only on row 1.
    let expected = vec![
        vec![Value::Int64(1), Value::Int64(100)],
        vec![Value::Int64(2), Value::Int64(-1)],
        vec![Value::Int64(3), Value::Int64(-1)],
    ];
    for sql in [
        "SELECT p.id, CASE WHEN (SELECT COUNT(*) FROM children c WHERE c.pid = p.id) = 1 \
                      THEN (SELECT c.x FROM children c WHERE c.pid = p.id) ELSE -1 END \
         FROM parents p ORDER BY p.id",
        "SELECT p.id, CASE p.id WHEN 1 THEN (SELECT c.x FROM children c WHERE c.pid = p.id) \
                      ELSE -1 END \
         FROM parents p ORDER BY p.id",
    ] {
        assert_eq!(query_rows(&engine, sql), expected, "{sql}");
    }
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id, CASE (SELECT COUNT(*) FROM children c WHERE c.pid = p.id) \
                          WHEN 1 THEN (SELECT c.x FROM children c WHERE c.pid = p.id) \
                          WHEN 2 THEN p.val END \
             FROM parents p ORDER BY p.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(2), Value::Int64(10)],
            vec![Value::Int64(3), Value::Int64(50)],
        ]
    );
    // Correlated IN (SELECT ...) + uncorrelated IN alongside correlated EXISTS.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id FROM parents p \
             WHERE p.val IN (SELECT c.x FROM children c WHERE c.pid = p.id) ORDER BY p.id"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id FROM parents p \
             WHERE p.id IN (SELECT id FROM nums WHERE id <= 2) \
               AND EXISTS (SELECT 1 FROM children c WHERE c.pid = p.id) ORDER BY p.id"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );
    // Correlated ARRAY(SELECT ...).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id, ARRAY(SELECT c.x FROM children c WHERE c.pid = p.id ORDER BY c.x) \
             FROM parents p ORDER BY p.id"
        ),
        vec![
            vec![
                Value::Int64(1),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int64,
                        "{100}"
                    )
                    .unwrap()
                ),
            ],
            vec![
                Value::Int64(2),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int64,
                        "{1,2}"
                    )
                    .unwrap()
                ),
            ],
            vec![
                Value::Int64(3),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int64,
                        "{50,60}"
                    )
                    .unwrap()
                ),
            ],
        ]
    );
    // ORDER BY explicit SELECT alias (`AS val`) takes precedence over outer column `p.val`.
    // Counts are: id=1 -> 1 (p.val=100), id=2 -> 2 (p.val=10), id=3 -> 2 (p.val=50).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT p.id, (SELECT COUNT(*) FROM children c WHERE c.pid = p.id) AS val \
             FROM parents p ORDER BY val DESC, p.id ASC"
        ),
        vec![
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(3), Value::Int64(2)],
            vec![Value::Int64(1), Value::Int64(1)],
        ]
    );

    // 8. Computed LEFT JOIN ON preserves unmatched left rows (both scan and aggregate paths).
    execute_sql(&engine, "CREATE TABLE jl (id BIGINT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE jr (id BIGINT PRIMARY KEY, label TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO jl VALUES (1), (2), (3)").unwrap();
    execute_sql(&engine, "INSERT INTO jr VALUES (2, 'two'), (4, 'four')").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT jl.id, jr.label FROM jl LEFT JOIN jr ON jl.id + 1 = jr.id ORDER BY jl.id"
        ),
        vec![
            vec![Value::Int64(1), Value::text("two")],
            vec![Value::Int64(2), Value::Null],
            vec![Value::Int64(3), Value::text("four")],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT jl.id, COUNT(jr.id) FROM jl LEFT JOIN jr ON jl.id + 1 = jr.id \
             GROUP BY jl.id ORDER BY jl.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(0)],
            vec![Value::Int64(3), Value::Int64(1)],
        ]
    );

    // 9. Strict qualifier checks across PK fast-path, ORDER BY, and derived pass_through.
    assert!(
        execute_sql(&engine, "SELECT * FROM nums AS x WHERE nums.id = 1").is_err(),
        "hidden table name must not resolve via PK fast path"
    );
    assert!(
        execute_sql(&engine, "SELECT id FROM nums AS x ORDER BY nums.id").is_err(),
        "hidden table name must not resolve in ORDER BY"
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT * FROM (SELECT id FROM nums) AS sub ORDER BY sub.v"
        )
        .is_err(),
        "unexposed inner column must not resolve via pass_through ORDER BY"
    );
}

#[test]
fn sql_round2_union_passthrough_corr_scope_agg_order_regex_colcap_and_i64_min() {
    let vfs = Arc::new(SimVfs::new(6299));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. Derived table & CTE with UNION ALL must filter ALL branches, never just branch 1.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT * FROM (SELECT 1 AS a UNION ALL SELECT 2 AS a) u WHERE a = 1"
        ),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "WITH u AS (SELECT 1 AS a UNION ALL SELECT 2 AS a) SELECT * FROM u WHERE a = 1"
        ),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT * FROM (SELECT 1 AS a UNION SELECT 2 AS a) u WHERE a = 2"
        ),
        vec![vec![Value::Int32(2)]]
    );

    // 2. Correlated nested subquery containing UNION must keep enclosing inner scope AND isolate
    //    sibling UNION branch aliases from each other.
    execute_sql(&engine, "CREATE TABLE co (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE cm (id BIGINT PRIMARY KEY, oid BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE TABLE cu1 (k BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE cu2 (k BIGINT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "INSERT INTO co VALUES (1, 100), (2, 200)").unwrap();
    execute_sql(&engine, "INSERT INTO cm VALUES (10, 1), (20, 2)").unwrap();
    execute_sql(&engine, "INSERT INTO cu1 VALUES (999)").unwrap();
    execute_sql(&engine, "INSERT INTO cu2 VALUES (10)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT co.id, ( \
                 SELECT COUNT(*) FROM cm \
                 WHERE cm.oid = co.id AND EXISTS ( \
                     SELECT 1 FROM cu1 WHERE cu1.k = cm.id \
                     UNION \
                     SELECT 1 FROM cu2 WHERE cu2.k = cm.id \
                 ) \
             ) AS hits FROM co ORDER BY co.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(0)],
        ]
    );
    // Sibling UNION branch 1 aliases cu1 as `a` (same alias as outer `co AS a`); branch 2 does
    // not declare `a`, so `a.id` in branch 2 must still bind to outer `co AS a`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a.id FROM co AS a WHERE EXISTS ( \
                 SELECT 1 FROM cu1 AS a WHERE a.k = 0 \
                 UNION \
                 SELECT 1 FROM cu2 WHERE cu2.k = a.id * 10 \
             ) ORDER BY a.id"
        ),
        vec![vec![Value::Int64(1)]]
    );

    // 3. Grouped ORDER BY with qualified table column vs colliding alias and unprojected GROUP BY.
    execute_sql(&engine, "CREATE TABLE gr (a BIGINT, b BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO gr VALUES (1, 10), (1, 20), (2, 30)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a AS b, COUNT(*) AS a FROM gr GROUP BY a ORDER BY gr.a DESC"
        ),
        vec![
            vec![Value::Int64(2), Value::Int64(1)],
            vec![Value::Int64(1), Value::Int64(2)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) AS cnt FROM gr GROUP BY a ORDER BY a DESC"
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
    );
    assert!(
        execute_sql(
            &engine,
            "SELECT a, COUNT(*) FROM gr GROUP BY a ORDER BY bogus.a"
        )
        .is_err(),
        "unknown qualifier in grouped ORDER BY must fail"
    );

    // 4. MAX_COLUMNS enforced on SELECT list, wildcard amplification, and RETURNING wildcards.
    execute_sql(
        &engine,
        "CREATE TABLE wide (c0 BIGINT, c1 BIGINT, c2 BIGINT, c3 BIGINT, c4 BIGINT, c5 BIGINT, c6 BIGINT, c7 BIGINT, c8 BIGINT, c9 BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO wide VALUES (0,1,2,3,4,5,6,7,8,9)").unwrap();
    let stars_200 = vec!["*"; 200].join(", ");
    assert!(
        execute_sql(&engine, &format!("SELECT {stars_200} FROM wide")).is_err(),
        "wildcard amplification > MAX_COLUMNS must be rejected"
    );
    assert!(
        execute_sql(
            &engine,
            &format!("SELECT {stars_200} FROM wide WHERE c0 + 0 = 0")
        )
        .is_err(),
        "expr_eval wildcard amplification > MAX_COLUMNS must be rejected"
    );
    assert!(
        execute_sql(
            &engine,
            &format!("UPDATE wide SET c0 = 1 RETURNING {stars_200}")
        )
        .is_err(),
        "RETURNING wildcard amplification > MAX_COLUMNS must be rejected"
    );
    let ones_1601 = vec!["1"; 1601].join(", ");
    assert!(
        execute_sql(&engine, &format!("SELECT {ones_1601}")).is_err(),
        "SELECT with > 1600 items must be rejected by parser"
    );

    // 5. Case-insensitive regex `~*` with non-ASCII literals must NOT invert \D/\W/\S.
    assert_eq!(
        query_rows(
            &engine,
            r"SELECT 'é5' ~* 'É\D', 'éx' ~* 'É\D', 'é!' ~* 'É\W', 'éa' ~* 'É\W', 'éx' ~* 'É\S', 'é ' ~* 'É\S'"
        ),
        vec![vec![
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
        ]]
    );

    // 6. -i64::MIN in float ROUND and scientific decimal parsing must never panic.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT ROUND(123.45::DOUBLE PRECISION, -9223372036854775808)"
        ),
        vec![vec![Value::float(0.0)]]
    );
    let sci = execute_sql(&engine, "SELECT CAST('1e-9223372036854775808' AS NUMERIC)");
    assert!(
        sci.is_ok()
            || matches!(
                sci,
                Err(Error::InvalidValue { .. } | Error::NumericOverflow)
            ),
        "scientific decimal underflow must not panic: {sci:?}"
    );
}

#[test]
fn sql_char_cap_bare_numeric_any_aliases_and_json_field_keys() {
    let engine = Engine::create(Arc::new(SimVfs::new(9876)), EngineConfig::default()).unwrap();

    // 1. CHAR(n) / CHARACTER(n) / BPCHAR(n) and VARCHAR(n) reject excessive lengths cleanly.
    for q in [
        "SELECT ''::char(4294967295)",
        "SELECT ''::character(65537)",
        "SELECT ''::bpchar(65537)",
        "CREATE TABLE bad_c (a CHAR(65537))",
        "CREATE TABLE bad_v (a VARCHAR(10485761))",
        "SELECT ''::char(99999999999999999999999999)",
    ] {
        let res = execute_sql(&engine, q);
        assert!(
            matches!(res, Err(Error::InvalidParameterValue { .. })),
            "expected InvalidParameterValue for {q}, got {res:?}"
        );
    }
    assert_eq!(
        query_rows(&engine, "SELECT LENGTH('a'::char(64))"),
        vec![vec![Value::Int64(64)]]
    );

    // 2. Bare ::numeric and CAST(<decimal> AS NUMERIC) preserve full untyped precision.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT 1.12345678::numeric, CAST(1.12345678 AS NUMERIC), \
                    1000000000000.5::numeric, 1.12345678::pg_catalog.numeric"
        ),
        vec![vec![
            Value::parse_decimal_untyped("1.12345678").unwrap(),
            Value::parse_decimal_untyped("1.12345678").unwrap(),
            Value::parse_decimal_untyped("1000000000000.5").unwrap(),
            Value::parse_decimal_untyped("1.12345678").unwrap(),
        ]]
    );
    // Explicit NUMERIC(p, s) still rounds/validates to declared scale.
    assert_eq!(
        query_rows(&engine, "SELECT 1.12345678::numeric(10, 2)"),
        vec![vec![Value::decimal(112, 2).unwrap()]]
    );

    // 3. Decimal = ANY(array) / ALL(array) compares without rounding array elements to LHS scale.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT 1.00 = ANY('{1.004}'), 1.00 = ANY('{1.000}'), \
                    1.00 < ALL('{1.004,1.005}'), 1.00 = ANY('{1.004,1.00}')"
        ),
        vec![vec![
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );

    // 4. Derived-table pass_through & flatten_derived_select preserve qualified/unqualified
    //    ORDER BY alias precedence and inner limit_expr/union semantics.
    execute_sql(&engine, "CREATE TABLE dt (a BIGINT PRIMARY KEY, b BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO dt VALUES (1, 30), (2, 10), (3, 20)").unwrap();
    // pass_through: ORDER BY sub.a must sort by inner `a` (1, 2, 3), NOT outer alias `sub.b AS a`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sub.b AS a FROM (SELECT a, b FROM dt) sub ORDER BY sub.a ASC"
        ),
        vec![
            vec![Value::Int64(30)],
            vec![Value::Int64(10)],
            vec![Value::Int64(20)],
        ]
    );
    // flatten_derived_select: ORDER BY sub.a with colliding outer alias `sub.b AS a` (plus expr).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT sub.b + 0 AS a FROM (SELECT a, b FROM dt) sub ORDER BY sub.a ASC"
        ),
        vec![
            vec![Value::Int64(30)],
            vec![Value::Int64(10)],
            vec![Value::Int64(20)],
        ]
    );
    // flatten_derived_select must NOT drop inner limit_expr or UNION.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a + 0 AS a FROM (SELECT a FROM dt ORDER BY a LIMIT 1 + 0) sub"
        ),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a + 0 AS a FROM (SELECT 1 AS a UNION ALL SELECT 2 AS a) sub ORDER BY a"
        ),
        vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]
    );

    // 5. Correlated subquery inner SELECT alias must NOT be hijacked by outer column in
    //    ORDER BY, GROUP BY, or HAVING.
    execute_sql(
        &engine,
        "CREATE TABLE out_t (id BIGINT PRIMARY KEY, k BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO out_t VALUES (1, 999), (2, 1)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE in_t (id BIGINT PRIMARY KEY, pid BIGINT, v BIGINT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO in_t VALUES (1, 1, 30), (2, 1, 10), (3, 1, 20), (4, 2, 50), (5, 2, 5)",
    )
    .unwrap();
    // Subquery aliases `v AS k` and orders by `k` (inner alias); outer also has `out_t.k`!
    assert_eq!(
        query_rows(
            &engine,
            "SELECT o.id, (SELECT i.v AS k FROM in_t i WHERE i.pid = o.id ORDER BY k ASC LIMIT 1) \
             FROM out_t o ORDER BY o.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(10)],
            vec![Value::Int64(2), Value::Int64(5)],
        ]
    );
    // Correlated subquery with inner `AS k` used in HAVING (`HAVING k > 25`) must NOT substitute outer `o.k = 999`.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT o.id, (SELECT SUM(i.v) AS k FROM in_t i WHERE i.pid = o.id GROUP BY i.pid HAVING k > 55) \
             FROM out_t o ORDER BY o.id"
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(60)],
            vec![Value::Int64(2), Value::Null],
        ]
    );

    // 6. JSON `->` and `->>` perform exact single-key lookup (keys containing `.`, empty key `""`,
    //    leading `"$."`, and nested chains) without splitting on `.` or stripping `"$."`.
    let doc = r#"{"http.method":"GET","http":{"method":"POST"},"":"empty_val","$.a":42,"a":99,"nested":{"k.1":"ok"}}"#;
    assert_eq!(
        query_rows(
            &engine,
            &format!(
                "SELECT '{doc}'::json ->> 'http.method', \
                        '{doc}'::json -> 'http.method', \
                        '{doc}'::json -> 'http' ->> 'method', \
                        '{doc}'::json ->> '', \
                        '{doc}'::json ->> '$.a', \
                        '{doc}'::json -> 'nested' ->> 'k.1', \
                        JSON_TEXT('{doc}'::json, 'http.method'), \
                        JSON_TEXT('{doc}'::json, '$.a')"
            )
        ),
        vec![vec![
            Value::text("GET"),
            Value::Json(rizzdb_core::Json::parse("\"GET\"").unwrap()),
            Value::text("POST"),
            Value::text("empty_val"),
            Value::text("42"),
            Value::text("ok"),
            Value::text("POST"),
            Value::text("99"),
        ]]
    );
    // Dynamic key expression (non-literal) also uses exact single-key lookup.
    assert_eq!(
        query_rows(
            &engine,
            &format!("SELECT '{doc}'::json ->> ('http' || '.' || 'method')")
        ),
        vec![vec![Value::text("GET")]]
    );
}

#[test]
fn sql_position_depth_dense_distinct_budget_stream_join_check_rename_and_ilike() {
    use rizzdb_query::QueryMemoryPool;
    let engine = Engine::create(Arc::new(SimVfs::new(9880)), EngineConfig::default()).unwrap();

    // 1. Deeply nested POSITION(... IN ...) hits MAX_EXPR_DEPTH cleanly (no stack overflow).
    let mut nested = "'a'".to_owned();
    for _ in 0..200 {
        nested = format!("POSITION({nested} IN 'b')");
    }
    let pos_res = execute_sql(&engine, &format!("SELECT {nested}"));
    assert!(
        matches!(pos_res, Err(Error::InvalidQuery { .. })),
        "expected depth limit error for nested POSITION, got {pos_res:?}"
    );

    // 2. DenseSeen::try_expand near i64::MAX across multiple batches must not panic.
    execute_sql(
        &engine,
        "CREATE TABLE ds_max (id BIGINT PRIMARY KEY, x BIGINT)",
    )
    .unwrap();
    {
        let mut tx = engine.begin();
        for i in 0..4100_i64 {
            let x = match i {
                0 => i64::MAX - 1,
                1 => i64::MAX,
                4099 => i64::MAX - 64,
                _ => i64::MAX - 1,
            };
            tx.insert(
                tx.table(&rizzdb_core::ObjectName::in_public("ds_max"))
                    .unwrap(),
                rizzdb_core::Row::new(vec![Value::Int64(i), Value::Int64(x)]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(DISTINCT x) FROM ds_max"),
        vec![vec![Value::Int64(3)]]
    );

    // 3. QueryMemoryPool enforcement in finish_agg_rows and sort_keys.
    let small_pool = QueryMemoryPool::new(512 * 1024);
    assert!(
        matches!(
            {
                let st = small_pool.statement();
                rizzdb_query::execute_sql_with(
                    &engine,
                    "SELECT g, REPEAT('a', 100000) FROM generate_series(1, 20) AS g GROUP BY g",
                    &st,
                )
            },
            Err(Error::MemoryBudgetExceeded { .. })
        ),
        "finish_agg_rows out_rows must enforce QueryMemoryPool"
    );
    // Chunked wide projection + external sort spills 20 × 100 KiB sort keys cleanly under 512 KiB,
    // while a single 600 KiB sort key exceeding the pool still fails with MemoryBudgetExceeded.
    {
        let st = small_pool.statement();
        let res = rizzdb_query::execute_sql_with(
            &engine,
            "SELECT 1 FROM generate_series(1, 20) AS g ORDER BY REPEAT('a', 100000)",
            &st,
        )
        .expect("chunked wide ORDER BY should spill within 512 KiB pool");
        assert!(matches!(res, rizzdb_query::SqlResult::Query(rs) if rs.row_count() == 20));
    }
    assert!(
        matches!(
            {
                let st = small_pool.statement();
                rizzdb_query::execute_sql_with(
                    &engine,
                    "SELECT 1 FROM generate_series(1, 4) AS g ORDER BY REPEAT('a', 600000)",
                    &st,
                )
            },
            Err(Error::MemoryBudgetExceeded { .. })
        ),
        "sort_keys must enforce QueryMemoryPool on oversized single key"
    );

    // 4. stream_join bounded chunking: 200 x 1000 = 200,000 joined pairs executes within a
    //    512 KiB QueryMemoryPool without OOMing.
    execute_sql(&engine, "CREATE TABLE ja (id BIGINT PRIMARY KEY, k BIGINT)").unwrap();
    execute_sql(&engine, "CREATE TABLE jb (id BIGINT PRIMARY KEY, k BIGINT)").unwrap();
    {
        let mut tx = engine.begin();
        let ta = tx.table(&rizzdb_core::ObjectName::in_public("ja")).unwrap();
        let tb = tx.table(&rizzdb_core::ObjectName::in_public("jb")).unwrap();
        for i in 0..200_i64 {
            tx.insert(
                ta,
                rizzdb_core::Row::new(vec![Value::Int64(i), Value::Int64(1)]),
            )
            .unwrap();
        }
        for i in 0..1000_i64 {
            tx.insert(
                tb,
                rizzdb_core::Row::new(vec![Value::Int64(i), Value::Int64(1)]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let join_pool = QueryMemoryPool::new(512 * 1024);
    let join_res = {
        let st = join_pool.statement();
        rizzdb_query::execute_sql_with(
            &engine,
            "SELECT COUNT(*) FROM ja JOIN jb ON ja.k = jb.k",
            &st,
        )
    }
    .unwrap();
    let SqlResult::Query(rs) = join_res else {
        panic!("expected query result");
    };
    assert_eq!(rs.to_rows(), vec![vec![Value::Int64(200_000)]]);

    // 5. ALTER TABLE RENAME COLUMN / DROP COLUMN with keyword columns and 3-part JSON dot-paths.
    execute_sql(
        &engine,
        "CREATE TABLE ck_kw (id BIGINT PRIMARY KEY, key BIGINT CHECK (key > 0))",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE ck_kw RENAME COLUMN key TO amount").unwrap();
    execute_sql(&engine, "INSERT INTO ck_kw VALUES (1, 10)").unwrap();
    assert!(
        execute_sql(&engine, "INSERT INTO ck_kw VALUES (2, -5)").is_err(),
        "rewritten CHECK (amount > 0) must reject negative amount"
    );
    execute_sql(&engine, "ALTER TABLE ck_kw ADD COLUMN key BIGINT DEFAULT 1").unwrap();
    assert!(
        execute_sql(&engine, "INSERT INTO ck_kw (id, amount) VALUES (3, -999)").is_err(),
        "adding column `key` must not hijack rewritten CHECK (amount > 0)"
    );

    execute_sql(
        &engine,
        "CREATE TABLE ck_j (id BIGINT PRIMARY KEY, doc JSON, CHECK (ck_j.doc.status = 'ok'))",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE ck_j RENAME COLUMN doc TO payload").unwrap();
    execute_sql(&engine, r#"INSERT INTO ck_j VALUES (1, '{"status":"ok"}')"#).unwrap();
    assert!(
        execute_sql(
            &engine,
            r#"INSERT INTO ck_j VALUES (2, '{"status":"bad"}')"#
        )
        .is_err(),
        "rewritten 3-part JSON CHECK must reject bad payload"
    );

    // Table-named JSON column `t.t.a`: renaming column `a` must NOT corrupt JSON key `.a`.
    execute_sql(
        &engine,
        "CREATE TABLE ck_tt (id BIGINT PRIMARY KEY, ck_tt JSON, a BIGINT, CHECK (ck_tt.ck_tt.a = 'ok'))",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE ck_tt RENAME COLUMN a TO b").unwrap();
    execute_sql(&engine, r#"INSERT INTO ck_tt VALUES (1, '{"a":"ok"}', 42)"#).unwrap();
    assert!(
        execute_sql(
            &engine,
            r#"INSERT INTO ck_tt VALUES (2, '{"a":"bad","b":"ok"}', 42)"#
        )
        .is_err(),
        "renaming column `a` must not rewrite JSON field `.a` to `.b`"
    );

    // 6. ILIKE ... ESCAPE with uppercase escape char + multi-char escape rejection +
    //    ambiguous ORDER BY alias in direct aggregate query.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT 'a%b' ILIKE 'aX%b' ESCAPE 'X', 'axzb' ILIKE 'aX%b' ESCAPE 'X'"
        ),
        vec![vec![Value::Bool(true), Value::Bool(false)]]
    );
    assert!(
        execute_sql(&engine, "SELECT 'a' LIKE 'a' ESCAPE 'ab'").is_err(),
        "multi-character ESCAPE string must be rejected"
    );
    execute_sql(
        &engine,
        "CREATE TABLE amb_agg (id BIGINT PRIMARY KEY, a BIGINT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO amb_agg VALUES (1, 10), (2, 20)").unwrap();
    assert!(
        execute_sql(
            &engine,
            "SELECT a + 1 AS x, a + 2 AS x, COUNT(*) FROM amb_agg GROUP BY a + 1, a + 2 ORDER BY x"
        )
        .is_err(),
        "ambiguous ORDER BY alias in grouped query must fail"
    );
}

#[test]
fn round5_check_niladic_and_flatten_derived_hardening() {
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(0x5055_0001));
        let engine = Engine::create(
            vfs,
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1a. Renaming a column named after a niladic SQL function must NOT rewrite the function
        //     call inside a CHECK constraint.
        execute_sql(
            &engine,
            r#"CREATE TABLE ck_niladic (
                id BIGINT PRIMARY KEY,
                "current_date" DATE,
                "current_user" TEXT,
                "current_schema" TEXT,
                created_at DATE,
                owner TEXT,
                sch TEXT,
                CHECK (created_at <= CURRENT_DATE),
                CHECK (owner = CURRENT_USER),
                CHECK (sch = CURRENT_SCHEMA)
            )"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"ALTER TABLE ck_niladic RENAME COLUMN "current_date" TO cutoff_date"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"ALTER TABLE ck_niladic RENAME COLUMN "current_user" TO other_user"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"ALTER TABLE ck_niladic RENAME COLUMN "current_schema" TO other_schema"#,
        )
        .unwrap();
        assert!(
            execute_sql(
                &engine,
                "INSERT INTO ck_niladic VALUES (1, NULL, NULL, NULL, '2099-01-01', CURRENT_USER, 'public')"
            )
            .is_err(),
            "{storage:?}: CURRENT_DATE CHECK must still reject 2099-01-01 after renaming column"
        );
        assert!(
            execute_sql(
                &engine,
                "INSERT INTO ck_niladic VALUES (2, NULL, 'mallory', NULL, '2020-01-01', 'mallory', 'public')"
            )
            .is_err(),
            "{storage:?}: CURRENT_USER CHECK must not be rewritten to other_user"
        );
        assert!(
            execute_sql(
                &engine,
                "INSERT INTO ck_niladic VALUES (3, NULL, NULL, 'evil', '2020-01-01', CURRENT_USER, 'evil')"
            )
            .is_err(),
            "{storage:?}: CURRENT_SCHEMA CHECK must not be rewritten to other_schema"
        );
        execute_sql(
            &engine,
            "INSERT INTO ck_niladic VALUES (4, NULL, NULL, NULL, '2020-01-01', CURRENT_USER, 'public')",
        )
        .unwrap();

        // 1b. Renaming a CHECK-referenced column TO `"current_schema"` must quote it so the
        //     rewritten CHECK still compares the column, not the niladic CURRENT_SCHEMA function.
        execute_sql(
            &engine,
            "CREATE TABLE ck_to_sch (id BIGINT PRIMARY KEY, s TEXT, CHECK (s = 'public'))",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"ALTER TABLE ck_to_sch RENAME COLUMN s TO "current_schema""#,
        )
        .unwrap();
        assert!(
            execute_sql(&engine, "INSERT INTO ck_to_sch VALUES (1, 'invalid_value')").is_err(),
            "{storage:?}: renamed column \"current_schema\" must remain quoted in CHECK"
        );
        execute_sql(&engine, "INSERT INTO ck_to_sch VALUES (2, 'public')").unwrap();

        // 1c. TRIM(LEADING/TRAILING/BOTH) keywords and 3-part schema.table.col in CHECK.
        execute_sql(
            &engine,
            "CREATE TABLE ck_trim (id BIGINT PRIMARY KEY, leading BIGINT, s TEXT, CHECK (TRIM(LEADING ' ' FROM s) <> ''))",
        )
        .unwrap();
        execute_sql(&engine, "ALTER TABLE ck_trim DROP COLUMN leading").unwrap();
        assert!(execute_sql(&engine, "INSERT INTO ck_trim VALUES (1, '   ')").is_err());
        execute_sql(&engine, "INSERT INTO ck_trim VALUES (2, ' ok ')").unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE ck_sch (id BIGINT PRIMARY KEY, x BIGINT, CHECK (public.ck_sch.x > 0))",
        )
        .unwrap();
        execute_sql(&engine, "ALTER TABLE ck_sch RENAME COLUMN x TO y").unwrap();
        assert!(execute_sql(&engine, "INSERT INTO ck_sch VALUES (1, -1)").is_err());
        execute_sql(&engine, "INSERT INTO ck_sch VALUES (2, 5)").unwrap();
        assert!(execute_sql(&engine, "ALTER TABLE ck_sch DROP COLUMN y").is_err());

        // 2. Derived-table & CTE flattening must never let hidden or renamed inner base columns
        //    hijack outer GROUP BY or HAVING aliases.
        execute_sql(
            &engine,
            "CREATE TABLE flat_t (id BIGINT PRIMARY KEY, x BIGINT, b BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO flat_t VALUES (1, 10, 100), (2, 10, 200)",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT 1 AS b, COUNT(*) FROM (SELECT x AS a FROM flat_t) s GROUP BY b"
            ),
            vec![vec![Value::Int32(1), Value::Int64(2)]],
            "{storage:?}: GROUP BY outer alias b must not be hijacked by hidden flat_t.b"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH s AS (SELECT x AS a, id AS c FROM flat_t) \
                 SELECT a + 1 AS b, a, SUM(c) FROM s GROUP BY a, b"
            ),
            vec![vec![Value::Int64(11), Value::Int64(10), Value::Int64(3)]],
            "{storage:?}: CTE GROUP BY outer alias b must not be hijacked by hidden flat_t.b"
        );

        execute_sql(
            &engine,
            "CREATE TABLE flat_h (id BIGINT PRIMARY KEY, b BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO flat_h VALUES (1, 100), (2, 100)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT c, COUNT(*) AS b FROM (SELECT b AS c FROM flat_h) s GROUP BY c HAVING b = 2"
            ),
            vec![vec![Value::Int64(100), Value::Int64(2)]],
            "{storage:?}: HAVING outer aggregate alias b must not be hijacked by renamed flat_h.b"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH s AS (SELECT b AS c FROM flat_h) \
                 SELECT c, COUNT(*) AS b FROM s GROUP BY c HAVING b = 100"
            ),
            Vec::<Vec<Value>>::new(),
            "{storage:?}: CTE HAVING b = 100 must return 0 rows when COUNT(*) = 2"
        );

        // 3. pass_through must reject ambiguous duplicate output aliases in ORDER BY.
        execute_sql(
            &engine,
            "CREATE TABLE pt_amb (id BIGINT PRIMARY KEY, x BIGINT, y BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO pt_amb VALUES (1, 10, 20)").unwrap();
        assert!(
            execute_sql(
                &engine,
                "SELECT x AS y, y FROM (SELECT x, y FROM pt_amb) s ORDER BY y"
            )
            .is_err(),
            "{storage:?}: ambiguous ORDER BY y on duplicate output names must fail"
        );
    }
}

#[test]
fn streaming_pk_range_dml_cancel_facet_budget_and_json_dollar_key() {
    use rizzdb_query::{QueryMemoryPool, StreamItem, execute_sql_query, prepare_sql};
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(7701)),
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. Chained `-> '$' ->> 'a'` must access literal "$" object key, not fuse to `$.a`.
        assert_eq!(
            query_rows(
                &engine,
                r#"SELECT JSON '{"$":{"a":1},"a":2}' -> '$' ->> 'a'"#
            ),
            vec![vec![Value::text("1")]],
            "{storage:?}: literal '$' key must not be stripped as JSONPath root"
        );
        assert_eq!(
            query_rows(&engine, r#"SELECT JSON '{"$":{"a":1}}' -> '$' ->> 'a'"#),
            vec![vec![Value::text("1")]],
            "{storage:?}: literal '$' key with no sibling 'a' must still resolve"
        );
        execute_sql(
            &engine,
            "CREATE TABLE jdoc (id BIGINT PRIMARY KEY, doc JSON)",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO jdoc VALUES (1, '{"$":{"a":1},"a":2,"nested":{"b":7}}')"#,
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT doc -> '$' ->> 'a', doc -> 'nested' ->> 'b' FROM jdoc"
            ),
            vec![vec![Value::text("1"), Value::text("7")]],
            "{storage:?}: table column -> '$' ->> 'a' and normal chaining must both match"
        );

        // 2. Streaming PK range fast path: 2,500 rows × 1 KiB payload (~2.5 MiB) under 512 KiB cap.
        execute_sql(
            &engine,
            "CREATE TABLE big_pk (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)",
        )
        .unwrap();
        let pad = "p".repeat(1024);
        let big_tid = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("big_pk"))
            .unwrap();
        let mut wtx = engine.begin();
        for i in 0..2_500_i64 {
            wtx.insert(
                big_tid,
                rizzdb_core::Row::new(vec![Value::Int64(i), Value::text(&format!("{pad}_{i}"))]),
            )
            .unwrap();
        }
        wtx.commit().unwrap();

        let pool = QueryMemoryPool::new(512 * 1024);

        // 2a. `LIMIT 1` projecting `id` succeeds comfortably inside 512 KiB budget (early-stop).
        let prep_lim1 = prepare_sql("SELECT id FROM big_pk WHERE id >= $1 LIMIT 1").unwrap();
        let rs = {
            let st = pool.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_lim1.query(&ro, &[Value::Int64(0)]))
            }
        }
        .unwrap();
        assert_eq!(rs.to_rows(), vec![vec![Value::Int64(0)]]);
        assert_eq!(pool.used(), 0);

        // 2b. `OFFSET` + `LIMIT` and RW transaction own-write overlay in primary-key order.
        let prep_page =
            prepare_sql("SELECT id FROM big_pk WHERE id >= $1 ORDER BY id ASC LIMIT 3 OFFSET 5")
                .unwrap();
        let page = {
            let st = pool.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_page.query(&ro, &[Value::Int64(100)]))
            }
        }
        .unwrap();
        assert_eq!(
            page.to_rows(),
            vec![
                vec![Value::Int64(105)],
                vec![Value::Int64(106)],
                vec![Value::Int64(107)],
            ]
        );
        let mut overlay_tx = engine.begin();
        rizzdb_query::execute_sql_in_txn(&mut overlay_tx, "DELETE FROM big_pk WHERE id = 1")
            .unwrap();
        rizzdb_query::execute_sql_in_txn(
            &mut overlay_tx,
            "INSERT INTO big_pk VALUES (-5, 'own_neg'), (5000, 'own_tail')",
        )
        .unwrap();
        let prep_five = prepare_sql("SELECT id FROM big_pk WHERE id >= $1 LIMIT 5").unwrap();
        let overlaid = prep_five
            .query(&overlay_tx, &[Value::Int64(-10)])
            .unwrap()
            .to_rows();
        assert_eq!(
            overlaid,
            vec![
                vec![Value::Int64(-5)],
                vec![Value::Int64(0)],
                vec![Value::Int64(2)],
                vec![Value::Int64(3)],
                vec![Value::Int64(4)],
            ],
            "{storage:?}: streaming PK range must merge uncommitted inserts and hides deletes in key order"
        );
        overlay_tx.abort();

        // 2c. Full materialized wide range exceeds 512 KiB budget, while `stream_query` streams
        //     all 2,500 wide rows within the same 512 KiB budget.
        let prep_all = prepare_sql("SELECT id, payload FROM big_pk WHERE id >= $1").unwrap();
        let err = {
            let st = pool.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_all.query(&ro, &[Value::Int64(0)]))
            }
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{storage:?}: expected MemoryBudgetExceeded on wide materialized PK range, got {err:?}"
        );
        assert_eq!(pool.used(), 0);

        let streamed = super::under(pool.statement(), |st| {
            let ro = engine.begin_read_only();
            st.run(&ro, || {
                let mut seen_cols = false;
                let mut row_count = 0usize;
                let total = prep_all.stream_query(&ro, &[Value::Int64(0)], |item| {
                    match item {
                        StreamItem::Columns(cols) => {
                            assert_eq!(cols.len(), 2);
                            seen_cols = true;
                        }
                        StreamItem::Batch(rb) => {
                            row_count += rb.len();
                        }
                    }
                    Ok(())
                })?;
                assert!(seen_cols);
                assert_eq!(total, row_count);
                Ok(total)
            })
        })
        .unwrap();
        assert_eq!(
            streamed, 2_500,
            "{storage:?}: stream_query must stream wide PK range within tight budget"
        );
        assert_eq!(pool.used(), 0);

        // 3. Cooperative cancellation on PK range, non-matching DML RowScan, and FK child scan.
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let err = {
            let st = std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            );
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_all.query(&ro, &[Value::Int64(0)]))
            }
        }
        .unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));

        let err = super::under(
            std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            ),
            |st| {
                let mut tx = engine.begin();
                let _entered = st.enter(&tx)?;
                rizzdb_query::execute_sql_in_txn(
                    &mut tx,
                    "DELETE FROM big_pk WHERE payload = 'never_matches'",
                )
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
            "{storage:?}: non-matching DELETE scan must honor cancellation, got {err:?}"
        );

        let err = super::under(
            std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            ),
            |st| {
                let mut tx = engine.begin();
                let _entered = st.enter(&tx)?;
                rizzdb_query::execute_sql_in_txn(
                    &mut tx,
                    "UPDATE big_pk SET payload = 'x' WHERE payload = 'never_matches'",
                )
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
            "{storage:?}: non-matching UPDATE scan must honor cancellation, got {err:?}"
        );

        execute_sql(&engine, "CREATE TABLE fk_p (id BIGINT PRIMARY KEY)").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE fk_c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES fk_p(id) ON DELETE RESTRICT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO fk_p VALUES (1)").unwrap();
        execute_sql(&engine, "INSERT INTO fk_c VALUES (10, 1), (11, 1)").unwrap();
        let err = super::under(
            std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            ),
            |st| {
                let mut tx = engine.begin();
                let _entered = st.enter(&tx)?;
                rizzdb_query::execute_sql_in_txn(&mut tx, "DELETE FROM fk_p WHERE id = 1")
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
            "{storage:?}: FK parent DELETE scan must honor cancellation, got {err:?}"
        );
        let restrict_err = execute_sql(&engine, "DELETE FROM fk_p WHERE id = 1").unwrap_err();
        assert!(
            matches!(restrict_err, rizzdb_core::Error::RestrictViolation(_)),
            "{storage:?}: expected RestrictViolation, got {restrict_err:?}"
        );

        // 4. High-cardinality SQL GROUP BY meters memory growth and honors cancellation.
        let ro = engine.begin_read_only();
        let group_sql = "SELECT payload, COUNT(*) FROM big_pk GROUP BY payload";
        let facet_pool = QueryMemoryPool::new(64 * 1024);
        let err = {
            let st = facet_pool.statement();
            st.run(&ro, || execute_sql_query(&ro, group_sql))
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{storage:?}: high-cardinality GROUP BY must meter memory growth, got {err:?}"
        );
        assert_eq!(facet_pool.used(), 0);
        let err = {
            let st =
                std::sync::Arc::new(rizzdb_query::Statement::new().with_cancel_flag(cancelled));
            st.run(&ro, || execute_sql_query(&ro, group_sql))
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
            "{storage:?}: high-cardinality GROUP BY must honor cancellation, got {err:?}"
        );
    }
}

#[test]
fn round_eight_scoping_virtualreader_pk_fast_path_and_decimal_avg() {
    use rizzdb_query::{QueryMemoryPool, StreamItem, prepare_sql};
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(8801)),
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. CTE pass_through & flatten_derived_select must never hijack FROM table_func(...).
        execute_sql(&engine, "CREATE TABLE t (x BIGINT)").unwrap();
        execute_sql(&engine, "INSERT INTO t VALUES (1)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "WITH g AS (SELECT 999 AS x) SELECT * FROM generate_series(1, 3) AS g"
            ),
            vec![
                vec![Value::Int32(1)],
                vec![Value::Int32(2)],
                vec![Value::Int32(3)],
            ],
            "{storage:?}: CTE g must not hijack generate_series(...) AS g via pass_through"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH generate_series AS (SELECT 999 AS x) SELECT * FROM generate_series(1, 3)"
            ),
            vec![
                vec![Value::Int32(1)],
                vec![Value::Int32(2)],
                vec![Value::Int32(3)],
            ],
            "{storage:?}: unaliased generate_series must not be hijacked by CTE generate_series"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH g AS (SELECT x AS g FROM t) SELECT DISTINCT g FROM generate_series(1, 3) AS g ORDER BY g"
            ),
            vec![
                vec![Value::Int32(1)],
                vec![Value::Int32(2)],
                vec![Value::Int32(3)],
            ],
            "{storage:?}: CTE g must not hijack generate_series(...) via flatten_derived_select"
        );

        // 2. Derived table & table function aliases must never shadow sibling base tables, CTEs,
        //    or expression subqueries.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT t.x, real_t.x FROM (SELECT 100 AS x) AS t CROSS JOIN t AS real_t"
            ),
            vec![vec![Value::Int32(100), Value::Int64(1)]],
            "{storage:?}: derived table alias t must not shadow sibling JOIN base table t"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT real_t.x, t.x FROM t AS real_t CROSS JOIN (SELECT 100 AS x) AS t"
            ),
            vec![vec![Value::Int64(1), Value::Int32(100)]],
            "{storage:?}: JOIN derived table alias t must not shadow FROM base table t"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT t.x, (SELECT x FROM t) AS base_x FROM (SELECT 100 AS x) AS t"
            ),
            vec![vec![Value::Int32(100), Value::Int64(1)]],
            "{storage:?}: derived table alias t must not shadow base table t in scalar subquery"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH t AS (SELECT 2 AS x) SELECT t.x, c.x FROM (SELECT 100 AS x) AS t CROSS JOIN t AS c"
            ),
            vec![vec![Value::Int32(100), Value::Int32(2)]],
            "{storage:?}: derived table alias t must not overwrite CTE t for sibling JOIN"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT t.t, real_t.x FROM generate_series(10, 10) AS t CROSS JOIN t AS real_t"
            ),
            vec![vec![Value::Int32(10), Value::Int64(1)]],
            "{storage:?}: table function alias t must not shadow sibling base table t"
        );

        // 3. VirtualReader preserves ADR-0058 case sensitivity for quoted tables & CTEs.
        execute_sql(&engine, r#"CREATE TABLE "T" (x BIGINT)"#).unwrap();
        execute_sql(&engine, r#"INSERT INTO "T" VALUES (7)"#).unwrap();
        assert_eq!(
            query_rows(&engine, r#"WITH t AS (SELECT 999 AS x) SELECT * FROM "T""#),
            vec![vec![Value::Int64(7)]],
            "{storage:?}: lowercase CTE t must not hijack quoted uppercase table \"T\""
        );
        assert_eq!(
            query_rows(
                &engine,
                r#"WITH "A" AS (SELECT 1 AS x), "a" AS (SELECT 2 AS x) SELECT "A".x, "a".x FROM "A" CROSS JOIN "a""#
            ),
            vec![vec![Value::Int32(1), Value::Int32(2)]],
            "{storage:?}: quoted CTEs \"A\" and \"a\" must remain distinct"
        );

        // 4. PK point and PK IN-list fast paths meter QueryMemoryPool, deduplicate across chunks,
        //    stream cleanly, and honor cooperative cancellation.
        execute_sql(
            &engine,
            "CREATE TABLE blobs (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)",
        )
        .unwrap();
        let mut wtx = engine.begin();
        let pad = "b".repeat(2048);
        for batch_start in (0..600_i64).step_by(100) {
            let mut sql = String::from("INSERT INTO blobs VALUES ");
            for i in batch_start..(batch_start + 100) {
                if i > batch_start {
                    sql.push(',');
                }
                sql.push_str(&format!("({i}, '{pad}_{i}')"));
            }
            rizzdb_query::execute_sql_in_txn(&mut wtx, &sql).unwrap();
        }
        let huge = "h".repeat(384 * 1024);
        rizzdb_query::execute_sql_in_txn(
            &mut wtx,
            &format!("INSERT INTO blobs VALUES (9999, '{huge}')"),
        )
        .unwrap();
        wtx.commit().unwrap();

        let mut in_list = String::from("SELECT id, payload FROM blobs WHERE id IN (");
        for i in 0..600_i64 {
            if i > 0 {
                in_list.push(',');
            }
            in_list.push_str(&i.to_string());
        }
        // Duplicate key 0 after the 256-key chunk boundary to verify cross-chunk deduplication.
        in_list.push_str(",0)");
        let prep_in = prepare_sql(&in_list).unwrap();

        let pool_600k = QueryMemoryPool::new(600 * 1024);
        let err = {
            let st = pool_600k.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_in.query(&ro, &[]))
            }
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{storage:?}: materialized PK IN-list must meter QueryMemoryPool, got {err:?}"
        );
        assert_eq!(pool_600k.used(), 0);

        let ro = engine.begin_read_only();
        let streamed = pool_600k
            .statement()
            .run(&ro, || {
                let mut rows = 0usize;
                let total = prep_in.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(rb) = item {
                        rows += rb.len();
                    }
                    Ok(())
                })?;
                assert_eq!(total, rows);
                Ok(total)
            })
            .unwrap();
        assert_eq!(
            streamed, 600,
            "{storage:?}: streaming PK IN-list must deduplicate across chunks and fit within budget"
        );
        assert_eq!(pool_600k.used(), 0);

        let prep_pt = prepare_sql("SELECT id, payload FROM blobs WHERE id = $1").unwrap();
        let tiny_pool = QueryMemoryPool::new(64 * 1024);
        let err = {
            let st = tiny_pool.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_pt.query(&ro, &[Value::Int64(9999)]))
            }
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
            "{storage:?}: PK point fast path must meter QueryMemoryPool, got {err:?}"
        );
        assert_eq!(tiny_pool.used(), 0);

        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let err = {
            let st = std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            );
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_pt.query(&ro, &[Value::Int64(0)]))
            }
        }
        .unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));
        let err = {
            let st =
                std::sync::Arc::new(rizzdb_query::Statement::new().with_cancel_flag(cancelled));
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || prep_in.query(&ro, &[]))
            }
        }
        .unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));

        // 5. AVG over DECIMAL(38, 0) when |SUM| >= 2^128 must succeed without spurious overflow.
        execute_sql(
            &engine,
            "CREATE TABLE big_dec (id BIGINT PRIMARY KEY, v DECIMAL(38, 0))",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO big_dec VALUES \
             (1, 99999999999999999999999999999999999999), \
             (2, 99999999999999999999999999999999999999), \
             (3, 99999999999999999999999999999999999999), \
             (4, 99999999999999999999999999999999999999)",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT AVG(v) FROM big_dec"),
            vec![vec![
                Value::decimal(99_999_999_999_999_999_999_999_999_999_999_999_999_i128, 0).unwrap()
            ]],
            "{storage:?}: AVG(DECIMAL(38, 0)) with SUM >= 2^128 must not overflow"
        );
    }
}

#[test]
fn round_nine_trim_array_json_budget_and_like_escape() {
    use rizzdb_query::QueryMemoryPool;
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(9901)),
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. O(N + M) LTRIM/RTRIM/BTRIM: 50k × 50k multibyte chars completes instantaneously and
        //    honors cooperative cancellation.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT LTRIM(REPEAT('é', 50000), REPEAT('à', 50000) || 'é'), \
                 RTRIM('xxéé', 'éà'), BTRIM('éàhelloàé', 'éà')"
            ),
            vec![vec![
                Value::text(""),
                Value::text("xx"),
                Value::text("hello"),
            ]],
            "{storage:?}: O(N+M) LTRIM/RTRIM/BTRIM must finish fast with exact results"
        );
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let err = {
            let st = std::sync::Arc::new(
                rizzdb_query::Statement::new().with_cancel_flag(Arc::clone(&cancelled)),
            );
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || {
                    rizzdb_query::execute_sql_query(
                        &ro,
                        "SELECT LTRIM(REPEAT('é', 2000), REPEAT('à', 2000))",
                    )
                })
            }
        }
        .unwrap_err();
        assert!(
            matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
            "{storage:?}: LTRIM must honor cancellation, got {err:?}"
        );

        // 2. parse_pg_array_with_hooks (ARRAY_UPPER and TEXT::TEXT[] casts) and JSON_BUILD_OBJECT
        //    meter amplification against QueryMemoryPool, and SUBSTR slices UTF-8 directly without
        //    Vec<char>.
        let pool_512k = QueryMemoryPool::new(512 * 1024);
        for sql in [
            "SELECT ('{' || REPEAT('a,', 100000) || 'a}')::TEXT[]",
            "SELECT ARRAY_UPPER('{' || REPEAT('a,', 100000) || 'a}', 1)",
            "SELECT JSON_BUILD_OBJECT('k', REPEAT('\x01', 300000))",
        ] {
            let err = {
                let st = pool_512k.statement();
                {
                    let ro = engine.begin_read_only();
                    st.run(&ro, || rizzdb_query::execute_sql_query(&ro, sql))
                }
            }
            .unwrap_err();
            assert!(
                matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
                "{storage:?}: expected MemoryBudgetExceeded for {sql}, got {err:?}"
            );
            assert_eq!(pool_512k.used(), 0);
        }
        // Malformed non-brace input rejects immediately as InvalidValue without allocating.
        let malformed_err = {
            let st = pool_512k.statement();
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || {
                    rizzdb_query::execute_sql_query(
                        &ro,
                        "SELECT ARRAY_UPPER(REPEAT('a ', 100000), 1)",
                    )
                })
            }
        }
        .unwrap_err();
        assert!(
            matches!(malformed_err, rizzdb_core::Error::InvalidValue { .. }),
            "{storage:?}: expected InvalidValue for non-brace array text, got {malformed_err:?}"
        );
        assert_eq!(pool_512k.used(), 0);
        let err = {
            let st =
                std::sync::Arc::new(rizzdb_query::Statement::new().with_cancel_flag(cancelled));
            {
                let ro = engine.begin_read_only();
                st.run(&ro, || {
                    rizzdb_query::execute_sql_query(
                        &ro,
                        "SELECT ARRAY_UPPER(REPEAT('a ', 1000), 1)",
                    )
                })
            }
        }
        .unwrap_err();
        assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));

        assert_eq!(
            query_rows(
                &engine,
                "SELECT SUBSTR('český jazyk', 2, 4), SUBSTR('český', 5), SUBSTR('hello', 0, 2), SUBSTR('hello', -1, 4), SUBSTR('hello', 10, 3)"
            ),
            vec![vec![
                Value::text("eský"),
                Value::text("ý"),
                Value::text("h"),
                Value::text("he"),
                Value::text(""),
            ]],
            "{storage:?}: char_indices SUBSTR must match SQL 1-based UTF-8 indexing"
        );

        // 3. LIKE / ILIKE ESCAPE '%': escaped '%%' is a literal '%', never a trailing wildcard,
        //    and a dangling trailing escape character is rejected.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT '' LIKE '%%' ESCAPE '%', \
                        'abc' LIKE 'abc%%' ESCAPE '%', \
                        'abc' ILIKE 'ABC%%' ESCAPE '%', \
                        'abc%' LIKE 'abc%%' ESCAPE '%', \
                        'abc%' ILIKE 'ABC%%' ESCAPE '%', \
                        '%' LIKE '%%' ESCAPE '%', \
                        'a%b' LIKE 'a%%b' ESCAPE '%'"
            ),
            vec![vec![
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
            ]],
            "{storage:?}: LIKE/ILIKE ESCAPE '%' must treat '%%' as literal '%'"
        );
        for bad_sql in [
            "SELECT 'anything' LIKE '%' ESCAPE '%'",
            "SELECT 'ab' LIKE 'a_' ESCAPE '_'",
            "SELECT 'abc' ILIKE 'abc\\' ESCAPE '\\'",
        ] {
            assert!(
                execute_sql(&engine, bad_sql).is_err(),
                "{storage:?}: dangling escape char must error for {bad_sql}"
            );
        }
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // exercises wall-clock statement timeout cancellation
fn round_eleven_canonical_decimal_to_f64_cancellable_like_and_case_sensitive_pk() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(0x1100_0001)),
            EngineConfig {
                row_storage: storage,
                ..EngineConfig::default()
            },
        )
        .unwrap();

        // 1. Canonical Decimal::to_f64: high-scale trailing-zero decimal matches Float64
        //    consistently across binder/pushdown, row eval, and CAST.
        execute_sql(
            &engine,
            "CREATE TABLE dec_f64 (id BIGINT PRIMARY KEY, x DOUBLE)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO dec_f64 VALUES (1, 0.1)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM dec_f64 WHERE x = 0.100000000000000000000000"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: bound Float64 = high-scale Decimal must match"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM dec_f64 WHERE x > 0.100000000000000000000000"
            ),
            Vec::<Vec<Value>>::new(),
            "{storage:?}: bound Float64 > equal high-scale Decimal must be empty"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT 0.100000000000000000000000::DOUBLE = 0.1::DOUBLE"
            ),
            vec![vec![Value::Bool(true)]],
            "{storage:?}: CAST high-scale Decimal to DOUBLE must match 0.1::DOUBLE"
        );

        // 2. Cancellable quadratic LIKE across columnar TextFilter pushdown, batch kernel,
        //    vectorized projection, and planner constant-folding.
        //    Text ends with 'b' so both 'a' and 'b' endpoints exist in the string, exercising the
        //    quadratic loop in `find_token_segment`.
        execute_sql(
            &engine,
            "CREATE TABLE t_like (id BIGINT PRIMARY KEY, s TEXT)",
        )
        .unwrap();
        let long_s = format!("{}bc", "a".repeat(200_000));
        let pat = format!("%{}b_%", "aa_".repeat(5_000));
        let ins_prep = rizzdb_query::prepare_sql("INSERT INTO t_like VALUES (1, $1)").unwrap();
        ins_prep.execute(&engine, &[Value::text(&long_s)]).unwrap();

        let paths = [
            (
                "colscan_text_filter",
                format!("SELECT id FROM t_like WHERE s LIKE '{pat}'"),
            ),
            (
                "batch_kernel_like_typed",
                format!("SELECT id FROM t_like WHERE s LIKE '{pat}' OR id = -1"),
            ),
            (
                "vec_expr_proj",
                format!("SELECT s LIKE '{pat}' FROM t_like"),
            ),
            (
                "rewrite_const_fold",
                format!("SELECT id FROM t_like WHERE '{long_s}' LIKE '{pat}'"),
            ),
        ];
        for (label, sql) in &paths {
            let start = Instant::now();
            let cancel = Arc::new(AtomicBool::new(false));
            let res = {
                let st = std::sync::Arc::new(
                    rizzdb_query::Statement::new()
                        .with_deadline(Some(Instant::now() + Duration::from_millis(30)))
                        .with_cancel_flag(cancel),
                );
                rizzdb_query::execute_sql_with(&engine, sql, &st)
            };
            let elapsed = start.elapsed();
            assert!(
                matches!(res, Err(Error::QueryCancelled { .. })),
                "{storage:?}/{label}: expected QueryCancelled, got {res:?} in {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "{storage:?}/{label}: cancellation took too long ({elapsed:?})"
            );
        }

        // 3. Case-sensitive PK nullability per ADR-0058: `"Id"` stays nullable when PK is `"id"`.
        execute_sql(
            &engine,
            r#"CREATE TABLE pk_case ("Id" INT, "id" INT, PRIMARY KEY ("id"))"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO pk_case ("Id", "id") VALUES (NULL, 1)"#,
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, r#"SELECT "Id", "id" FROM pk_case"#),
            vec![vec![Value::Null, Value::Int32(1)]]
        );
        assert!(
            execute_sql(
                &engine,
                r#"INSERT INTO pk_case ("Id", "id") VALUES (1, NULL)"#,
            )
            .is_err(),
            "{storage:?}: primary key column \"id\" must remain NOT NULL"
        );
    }
}

/// Regression test for:
/// 1. Row-order-invariant `COUNT/SUM/AVG(DISTINCT)` and single-type `GROUP BY` over mixed numeric
///    `CASE` / `COALESCE` expressions near `2^53` (no duplicate identical `Float64` group keys).
/// 2. Rejection (`Error::Unsupported`) of correlated subqueries whose aggregates reference outer
///    columns and zero inner columns (in `SELECT`, `HAVING`, `ORDER BY`, `EXISTS`, `STRING_AGG`,
///    and on empty outer tables), while preserving mixed inner+outer aggregates.
#[test]
fn numeric_set_transitivity_case_group_key_unification_and_correlated_outer_agg_guard() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(5199)),
            EngineConfig {
                row_storage: storage,
                ..EngineConfig::default()
            },
        )
        .unwrap();

        // 1. Mixed Int64 / Decimal / Float64 CASE & COALESCE expressions near 2^53.
        execute_sql(&engine, "CREATE TABLE ord_a (id BIGINT PRIMARY KEY)").unwrap();
        execute_sql(&engine, "INSERT INTO ord_a VALUES (1), (2), (3)").unwrap();
        execute_sql(&engine, "CREATE TABLE ord_b (id BIGINT PRIMARY KEY)").unwrap();
        execute_sql(&engine, "INSERT INTO ord_b VALUES (3), (2), (1)").unwrap();

        let case_expr = "CASE WHEN id = 1 THEN 9007199254740993 \
                         WHEN id = 2 THEN CAST(9007199254740993 AS DECIMAL(20, 0)) \
                         ELSE CAST(9007199254740992 AS DOUBLE PRECISION) END";

        let qa_cnt = query_rows(
            &engine,
            &format!("SELECT COUNT(DISTINCT {case_expr}) FROM ord_a"),
        );
        let qb_cnt = query_rows(
            &engine,
            &format!("SELECT COUNT(DISTINCT {case_expr}) FROM ord_b"),
        );
        assert_eq!(qa_cnt, vec![vec![Value::Int64(1)]], "{storage:?}");
        assert_eq!(
            qb_cnt, qa_cnt,
            "{storage:?}: COUNT(DISTINCT) must be row-order-invariant"
        );

        let qa_grp = query_rows(
            &engine,
            &format!("SELECT {case_expr} AS k, COUNT(*) FROM ord_a GROUP BY k"),
        );
        let qb_grp = query_rows(
            &engine,
            &format!("SELECT {case_expr} AS k, COUNT(*) FROM ord_b GROUP BY k"),
        );
        assert_eq!(
            qa_grp,
            vec![vec![Value::float(9_007_199_254_740_992.0), Value::Int64(3)]],
            "{storage:?}: GROUP BY CASE must collapse into 1 unified Float64 group"
        );
        assert_eq!(qb_grp, qa_grp, "{storage:?}");

        // COALESCE(int_col, float_col) in GROUP BY also unifies cleanly to 1 group.
        execute_sql(
            &engine,
            "CREATE TABLE mix_col (id BIGINT PRIMARY KEY, iv BIGINT, fv DOUBLE PRECISION)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO mix_col VALUES (1, 9007199254740993, NULL), (2, NULL, 9007199254740992.0), (3, NULL, 10.1)",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT COALESCE(iv, fv) AS k, COUNT(*) FROM mix_col WHERE id IN (1, 2) GROUP BY COALESCE(iv, fv)"
            ),
            vec![vec![Value::float(9_007_199_254_740_992.0), Value::Int64(2)]],
            "{storage:?}: GROUP BY COALESCE(BIGINT, DOUBLE) must produce 1 unified group"
        );
        // Binary predicate `double_col = 10.1` continues to match.
        assert_eq!(
            query_rows(&engine, "SELECT id FROM mix_col WHERE fv = 10.1"),
            vec![vec![Value::Int64(3)]],
            "{storage:?}: double_col = 10.1 must keep matching"
        );

        // 2. Correlated subqueries aggregating outer-only columns must fail with Error::Unsupported.
        execute_sql(
            &engine,
            "CREATE TABLE a_outer (id BIGINT PRIMARY KEY, v BIGINT, name TEXT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO a_outer VALUES (1, 10, 'alpha'), (2, 20, 'beta')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE a_empty (id BIGINT PRIMARY KEY, v BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE b_inner (id BIGINT PRIMARY KEY, x BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO b_inner VALUES (1, 5), (2, 7)").unwrap();

        for bad_sql in [
            "SELECT (SELECT SUM(a_outer.v) FROM b_inner WHERE b_inner.id = 1) FROM a_outer",
            "SELECT (SELECT SUM(a_outer.v) FROM b_inner) FROM a_outer",
            "SELECT (SELECT SUM(a_outer.v + 1) FROM b_inner) FROM a_outer",
            "SELECT (SELECT COUNT(a_outer.v) FROM b_inner) FROM a_outer",
            "SELECT (SELECT STRING_AGG(a_outer.name, ',') FROM b_inner) FROM a_outer",
            "SELECT (SELECT 1 FROM b_inner HAVING SUM(a_outer.v) > 0) FROM a_outer",
            "SELECT (SELECT b_inner.id FROM b_inner ORDER BY SUM(a_outer.v) LIMIT 1) FROM a_outer",
            "SELECT id FROM a_outer WHERE EXISTS (SELECT 1 FROM b_inner HAVING MAX(a_outer.v) > 0)",
            "SELECT (SELECT SUM(a_empty.v) FROM b_inner) FROM a_empty",
        ] {
            let err = execute_sql(&engine, bad_sql).unwrap_err();
            assert!(
                matches!(err, Error::Unsupported { .. }),
                "{storage:?}: expected Unsupported for `{bad_sql}`, got {err:?}"
            );
        }

        // 3. Mixed inner+outer and pure-inner aggregates inside correlated subqueries still work.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a_outer.id, (SELECT SUM(b_inner.x + a_outer.v) FROM b_inner) FROM a_outer ORDER BY a_outer.id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(32)],
                vec![Value::Int64(2), Value::Int64(52)],
            ],
            "{storage:?}: mixed inner+outer aggregate SUM(b.x + a.v) must stay supported"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a_outer.id, (SELECT SUM(b_inner.x) FROM b_inner WHERE b_inner.id = a_outer.id) FROM a_outer ORDER BY a_outer.id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(5)],
                vec![Value::Int64(2), Value::Int64(7)],
            ],
            "{storage:?}: inner aggregate correlated via WHERE must stay supported"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a_outer.id, (SELECT COUNT(*) FROM b_inner WHERE b_inner.id = a_outer.id) FROM a_outer ORDER BY a_outer.id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(1)],
                vec![Value::Int64(2), Value::Int64(1)],
            ],
            "{storage:?}: COUNT(*) in correlated subquery must stay supported"
        );
    }
}

#[test]
fn json_null_math_union_types_in_subquery_decimal_float_date_ts_and_branch_inference() {
    use rizzdb_core::TimestampMicros;
    use rizzdb_log::Vfs;
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x14_0003));
        let engine = Engine::create(
            vfs,
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. JSON `null` passed to math functions (`SQRT`/`EXP`/`LN`/`POWER`/`POW`) returns SQL
        //    NULL cleanly without hitting an `unreachable!` panic.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT SQRT('null'::json), EXP('null'::json), LN('null'::json), POWER('null'::json, 2), POW(2, 'null'::json)"
            ),
            vec![vec![
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
            ]],
            "{storage:?}: math functions on 'null'::json must return NULL"
        );
        execute_sql(
            &engine,
            "CREATE TABLE jdocs (id BIGINT PRIMARY KEY, doc JSON)",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO jdocs VALUES (1, '{"x": null}'), (2, '{"x": 9}'), (3, '{}')"#,
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id, SQRT(doc -> 'x') FROM jdocs ORDER BY id"
            ),
            vec![
                vec![Value::Int64(1), Value::Null],
                vec![Value::Int64(2), Value::float(3.0)],
                vec![Value::Int64(3), Value::Null],
            ],
            "{storage:?}: SQRT(doc -> 'x') must handle JSON null cleanly"
        );

        // 2. UNION promotes DATE + TIMESTAMP to TIMESTAMP (deduplicating midnight equality),
        //    lets untyped NULL adopt concrete types, and rejects incompatible types.
        let ts_mid = Value::Timestamp(TimestampMicros::parse("2024-01-01T00:00:00").unwrap());
        let ts_noon = Value::Timestamp(TimestampMicros::parse("2024-01-01T12:30:00").unwrap());
        assert_eq!(
            query_rows(
                &engine,
                "SELECT DATE '2024-01-01' UNION SELECT TIMESTAMP '2024-01-01 00:00:00'"
            ),
            vec![vec![ts_mid.clone()]],
            "{storage:?}: DATE UNION midnight TIMESTAMP must deduplicate to 1 TIMESTAMP row"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT DATE '2024-01-01' UNION SELECT TIMESTAMP '2024-01-01 12:30:00' ORDER BY 1"
            ),
            vec![vec![ts_mid.clone()], vec![ts_noon.clone()]],
            "{storage:?}: DATE UNION non-midnight TIMESTAMP must produce 2 TIMESTAMP rows"
        );
        assert_eq!(
            query_rows(&engine, "SELECT NULL UNION SELECT 1 ORDER BY 1"),
            vec![vec![Value::Int32(1)], vec![Value::Null]],
            "{storage:?}: untyped NULL UNION INT must adopt INT"
        );
        assert_eq!(
            query_rows(&engine, "SELECT 1 UNION SELECT NULL ORDER BY 1"),
            vec![vec![Value::Int32(1)], vec![Value::Null]],
            "{storage:?}: INT UNION untyped NULL must stay INT"
        );
        assert_eq!(
            query_rows(&engine, "SELECT NULL UNION SELECT 'a' ORDER BY 1"),
            vec![vec![Value::text("a")], vec![Value::Null]],
            "{storage:?}: untyped NULL UNION TEXT must adopt TEXT"
        );
        assert_eq!(
            query_rows(&engine, "SELECT 10 UNION SELECT '2' ORDER BY 1"),
            vec![vec![Value::Int32(2)], vec![Value::Int32(10)]],
            "{storage:?}: untyped string literal in UNION adopts sibling integer type"
        );
        for bad_lit_union in [
            "SELECT 'a' UNION SELECT 1",
            "SELECT CAST(NULL AS INT) UNION SELECT 'x'",
            "SELECT id FROM jdocs WHERE 1 = 0 UNION SELECT 'x'",
        ] {
            let err = execute_sql(&engine, bad_lit_union).unwrap_err();
            assert!(
                matches!(err, Error::InvalidValue { .. }),
                "{storage:?}: `{bad_lit_union}` must reject invalid untyped literal (22P02), got {err:?}"
            );
        }
        for bad_union in [
            "SELECT 10 UNION SELECT '2'::text",
            "SELECT 'a'::text UNION SELECT 1",
            "SELECT CAST(NULL AS INT) UNION SELECT 'x'::text",
            "SELECT id FROM jdocs WHERE 1 = 0 UNION SELECT 'x'::text",
        ] {
            let err = execute_sql(&engine, bad_union).unwrap_err();
            assert!(
                matches!(err, Error::InvalidQuery { .. }),
                "{storage:?}: `{bad_union}` must reject incompatible UNION types, got {err:?}"
            );
        }

        // 3. `IN (SELECT ...)` / `NOT IN (SELECT ...)` matches `=` / PostgreSQL for Decimal vs
        //    Float64, and supports Date vs Timestamp cross-kind comparisons across `=` and `IN`.
        execute_sql(
            &engine,
            "CREATE TABLE mix_num (id BIGINT PRIMARY KEY, dec_v DECIMAL(38, 0), f_v DOUBLE PRECISION)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO mix_num VALUES (1, 9007199254740993, 9007199254740992.0), (2, 10, 20.0)",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id FROM mix_num WHERE dec_v = f_v"),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: baseline Decimal = Float64"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM mix_num WHERE dec_v IN (SELECT f_v FROM mix_num)"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: Decimal IN (SELECT Float64) must match `=`"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM mix_num WHERE dec_v NOT IN (SELECT f_v FROM mix_num)"
            ),
            vec![vec![Value::Int64(2)]],
            "{storage:?}: Decimal NOT IN (SELECT Float64) must match `=`"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM mix_num WHERE f_v IN (SELECT dec_v FROM mix_num)"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: Float64 IN (SELECT Decimal) must match `=`"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM mix_num WHERE f_v NOT IN (SELECT dec_v FROM mix_num)"
            ),
            vec![vec![Value::Int64(2)]],
            "{storage:?}: Float64 NOT IN (SELECT Decimal) must match `=`"
        );

        execute_sql(
            &engine,
            "CREATE TABLE temporal_t (id BIGINT PRIMARY KEY, d DATE, ts TIMESTAMP)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO temporal_t VALUES (1, DATE '2024-01-01', TIMESTAMP '2024-01-01 00:00:00'), (2, DATE '2024-01-02', TIMESTAMP '2024-01-02 12:00:00')",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id FROM temporal_t WHERE d = ts"),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: DATE = TIMESTAMP"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM temporal_t WHERE d IN (SELECT ts FROM temporal_t)"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: DATE IN (SELECT TIMESTAMP)"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM temporal_t WHERE ts IN (SELECT d FROM temporal_t)"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: TIMESTAMP IN (SELECT DATE)"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM temporal_t WHERE ts = DATE '2024-01-01'"
            ),
            vec![vec![Value::Int64(1)]],
            "{storage:?}: TIMESTAMP = DATE literal"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM temporal_t WHERE d = TIMESTAMP '2024-01-02 12:00:00'"
            ),
            Vec::<Vec<Value>>::new(),
            "{storage:?}: DATE = non-midnight TIMESTAMP literal"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT DISTINCT CASE WHEN id = 1 THEN d ELSE ts END FROM temporal_t WHERE id = 1 OR ts = TIMESTAMP '2024-01-01 00:00:00'"
            ),
            vec![vec![ts_mid]],
            "{storage:?}: CASE mixing DATE and TIMESTAMP unifies to TIMESTAMP"
        );

        // 4. Typed Float64 and Text branches (`UPPER`, a scalar subquery) have no common type:
        //    the statement fails when bound, as in PostgreSQL, whatever branch runs.
        for sql in [
            "SELECT CASE WHEN 1 = 0 THEN 1.5::float8 ELSE UPPER('42') END",
            "SELECT COALESCE(NULL::float8, UPPER('42'))",
            "SELECT CASE WHEN 1 = 0 THEN 1.5::float8 ELSE (SELECT '42') END",
        ] {
            let err = execute_sql(&engine, sql).unwrap_err();
            assert!(
                err.to_string().contains("cannot be matched"),
                "{storage:?}: {sql}: {err:?}"
            );
        }
        let err = execute_sql(
            &engine,
            "SELECT CASE WHEN id = 1 THEN 1.5::float8 ELSE UPPER('42') END FROM mix_num",
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::InvalidQuery { .. }),
            "{storage:?}: mixed Float64 and Text CASE output must error, got {err:?}"
        );
        let prep = rizzdb_query::prepare_sql("SELECT CASE WHEN 1 = 0 THEN 1.5::float8 ELSE $1 END")
            .unwrap();
        let param_res = prep.execute(&engine, &[Value::text("42")]).unwrap();
        let rizzdb_query::SqlResult::Query(rs) = param_res else {
            panic!("expected query result");
        };
        // A text parameter value is an untyped literal (PostgreSQL's unspecified parameter
        // type), so it takes the float8 branch's type.
        assert_eq!(
            rs.to_rows(),
            vec![vec![Value::float(42.0)]],
            "{storage:?}: CASE with an untyped $1 takes the float8 branch's type"
        );
        // Valid numeric + NULL CASE still unifies to Float64.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT DISTINCT CASE WHEN id = 1 THEN 1 WHEN id = 2 THEN 1.0::float8 ELSE NULL END FROM mix_num"
            ),
            vec![vec![Value::float(1.0)]],
            "{storage:?}: CASE with Int64, Float64, and NULL must still unify to Float64"
        );
    }
}

#[test]
fn sql_array_element_casts_nullif_typing_and_group_join_scoping() {
    use rizzdb_log::Vfs;
    use rizzdb_txn::RowStorage;

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x15_0003));
        let engine = Engine::create(
            vfs,
            EngineConfig {
                row_storage: storage,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. P0-1: `::type[]` and `CAST(... AS type[])` preserve element casts and validation
        //    both in standalone ARRAY literals / string array literals and inside ANY/ALL.
        assert_eq!(
            query_rows(&engine, "SELECT 1 = ANY(ARRAY[1.4, 2.6]::int[])"),
            vec![vec![Value::Bool(true)]],
            "{storage:?}: 1 = ANY(ARRAY[1.4, 2.6]::int[])"
        );
        assert_eq!(
            query_rows(&engine, "SELECT 3 = ANY(ARRAY[1.4, 2.6]::int[])"),
            vec![vec![Value::Bool(true)]],
            "{storage:?}: 3 = ANY(ARRAY[1.4, 2.6]::int[])"
        );
        assert_eq!(
            query_rows(&engine, "SELECT 1 = ANY(ARRAY['1', '2']::int[])"),
            vec![vec![Value::Bool(true)]],
            "{storage:?}: 1 = ANY(ARRAY['1', '2']::int[])"
        );
        assert_eq!(
            query_rows(&engine, "SELECT ARRAY[1.4, 2.6]::int[]"),
            vec![vec![Value::Array(
                rizzdb_core::ArrayVal::parse_pg_text(rizzdb_core::ArrayElemType::Int32, "{1,3}")
                    .unwrap()
            )]],
            "{storage:?}: ARRAY[1.4, 2.6]::int[]"
        );
        assert_eq!(
            query_rows(&engine, "SELECT CAST(ARRAY[1.4, NULL, 2.6] AS int[])"),
            vec![vec![Value::Array(
                rizzdb_core::ArrayVal::parse_pg_text(
                    rizzdb_core::ArrayElemType::Int32,
                    "{1,NULL,3}"
                )
                .unwrap()
            )]],
            "{storage:?}: CAST(ARRAY[1.4, NULL, 2.6] AS int[])"
        );
        assert_eq!(
            query_rows(&engine, "SELECT '{1,2}'::int[], 1 = ANY('{1,2}'::int[])"),
            vec![vec![
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int32,
                        "{1,2}"
                    )
                    .unwrap()
                ),
                Value::Bool(true)
            ]],
            "{storage:?}: string literal ::int[]"
        );
        assert!(
            execute_sql(&engine, "SELECT ARRAY['not_an_int']::int[]").is_err(),
            "{storage:?}: invalid element cast in ARRAY['not_an_int']::int[] must error"
        );
        assert!(
            execute_sql(&engine, "SELECT 1 = ANY(ARRAY['not_an_int']::int[])").is_err(),
            "{storage:?}: invalid element cast in ANY(ARRAY['not_an_int']::int[]) must error"
        );
        assert!(
            execute_sql(&engine, "SELECT '{not_an_int}'::int[]").is_err(),
            "{storage:?}: invalid element cast in '{{not_an_int}}'::int[] must error"
        );

        // 2. P0-2: `NULLIF(a, b)` takes the type of `a`, never `common_type(a, b)`, so wrapping in
        //    COALESCE does not downcast `Int64(9007199254740993)` through lossy `Float64`.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT COALESCE(NULLIF(9007199254740993, 2.0::float8), 0), \
                        COALESCE(NULLIF(9007199254740993, 2.0::float8), 0) = 9007199254740993"
            ),
            vec![vec![Value::Int64(9_007_199_254_740_993), Value::Bool(true)]],
            "{storage:?}: NULLIF(int64, float8) inside COALESCE must preserve exact Int64"
        );

        // 3. P1-1: Correlated subqueries in SELECT and HAVING alongside GROUP BY.
        execute_sql(
            &engine,
            "CREATE TABLE g1 (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE g2 (id BIGINT PRIMARY KEY, grp BIGINT, w BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO g1 VALUES (1, 10, 5), (2, 10, 7), (3, 20, 3)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO g2 VALUES (1, 10, 100), (2, 10, 200), (3, 20, 50)",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT g1.grp, SUM(g1.v), (SELECT MAX(g2.w) FROM g2 WHERE g2.grp = g1.grp) AS mw \
                 FROM g1 GROUP BY g1.grp \
                 HAVING (SELECT COUNT(*) FROM g2 WHERE g2.grp = g1.grp) >= 2 \
                 ORDER BY g1.grp"
            ),
            vec![vec![Value::Int64(10), Value::Int64(12), Value::Int64(200)]],
            "{storage:?}: correlated subqueries in SELECT & HAVING with GROUP BY"
        );

        // 4. P1-2: `GROUP BY` referencing an aliased `SelectItem::Column` alongside expr agg.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT grp AS x, SUM(v) + 1 FROM g1 GROUP BY x ORDER BY x"
            ),
            vec![
                vec![Value::Int64(10), Value::Int64(13)],
                vec![Value::Int64(20), Value::Int64(4)],
            ],
            "{storage:?}: GROUP BY SelectItem::Column alias with aggregate expression"
        );

        // 5. `SUM` is int8 (ADR-0058, amended): a group total past i64 overflows also when
        //    `SUM(...)` appears only in HAVING / ORDER BY.
        execute_sql(
            &engine,
            "CREATE TABLE big_sum (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO big_sum VALUES \
             (1, 1, 9000000000000000000), (2, 1, 9000000000000000000), \
             (3, 2, 10), (4, 2, 20)",
        )
        .unwrap();
        for sql in [
            "SELECT grp FROM big_sum GROUP BY grp HAVING SUM(v) > 100 ORDER BY grp",
            "SELECT grp FROM big_sum GROUP BY grp ORDER BY SUM(v) DESC",
        ] {
            assert!(
                matches!(execute_sql(&engine, sql), Err(Error::NumericOverflow)),
                "{storage:?}: {sql}"
            );
        }
        assert_eq!(
            query_rows(
                &engine,
                "SELECT grp FROM big_sum WHERE grp = 2 GROUP BY grp HAVING SUM(v) > 10"
            ),
            vec![vec![Value::Int64(2)]],
            "{storage:?}"
        );

        // 6. P1-4: Left-to-right column qualification when lifting complex INNER JOIN ON past
        //    later joins that introduce a same-named column.
        execute_sql(&engine, "CREATE TABLE ja (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE jb (id BIGINT PRIMARY KEY, y BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE jc (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
        execute_sql(&engine, "INSERT INTO ja VALUES (1, 10), (2, 20)").unwrap();
        execute_sql(&engine, "INSERT INTO jb VALUES (1, 11), (2, 99)").unwrap();
        execute_sql(&engine, "INSERT INTO jc VALUES (1, 500), (2, 600)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT ja.id, jc.x FROM ja \
                 INNER JOIN jb ON x + 1 = y \
                 INNER JOIN jc ON jb.id = jc.id \
                 ORDER BY ja.id"
            ),
            vec![vec![Value::Int64(1), Value::Int64(500)]],
            "{storage:?}: complex INNER JOIN ON unqualified `x` must bind left-to-right to `ja.x`"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT ja.id, COUNT(jc.x) FROM ja \
                 INNER JOIN jb ON x + 1 = y \
                 INNER JOIN jc ON jb.id = jc.id \
                 GROUP BY ja.id ORDER BY ja.id"
            ),
            vec![vec![Value::Int64(1), Value::Int64(1)]],
            "{storage:?}: aggregate complex INNER JOIN ON unqualified `x` must bind to `ja.x`"
        );
    }
}

#[test]
fn sql_correlated_string_agg_distinct_trim_union_values_any_group_join_and_limit_subqueries() {
    use rizzdb_txn::RowStorage;
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(
                0x6400 + if storage == RowStorage::Column { 1 } else { 0 },
            )),
            EngineConfig {
                row_storage: storage,
                wal_preallocation: rizzdb_txn::WalPreallocation::Off,
                ..EngineConfig::default()
            },
        )
        .unwrap();

        // 1. P0-1: STRING_AGG(DISTINCT <correlated subquery>, delim) must aggregate across the
        //    group rather than splitting groups by adding `__corr_0` to GROUP BY.
        execute_sql(
            &engine,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT, u_id BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, name TEXT, val BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO u VALUES (1, 'a', 10), (2, 'b', 20)").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t VALUES (1, 10, 1), (2, 10, 2), (3, 10, 1)",
        )
        .unwrap();
        let rows = query_rows(
            &engine,
            "SELECT t.k, STRING_AGG(DISTINCT (SELECT u.name FROM u WHERE u.id = t.u_id), ',') \
             FROM t GROUP BY t.k",
        );
        assert_eq!(
            rows.len(),
            1,
            "{storage:?}: STRING_AGG(DISTINCT corr) must keep 1 group"
        );
        assert_eq!(rows[0][0], Value::Int64(10));
        let agg_s = match &rows[0][1] {
            Value::Text(s) => s.as_ref(),
            other => panic!("expected Text, got {other:?}"),
        };
        let mut parts: Vec<&str> = agg_s.split(',').collect();
        parts.sort_unstable();
        assert_eq!(
            parts,
            vec!["a", "b"],
            "{storage:?}: STRING_AGG(DISTINCT corr) values"
        );

        // 2. P1-2: Correlated non-aggregate subquery referencing ungrouped outer column must error.
        let err_ungrouped = execute_sql(
            &engine,
            "SELECT t.k, COUNT(*), (SELECT u.name FROM u WHERE u.id = t.u_id) \
             FROM t GROUP BY t.k",
        )
        .unwrap_err();
        assert!(
            err_ungrouped.to_string().contains("GROUP BY"),
            "{storage:?}: ungrouped outer ref in correlated subquery must error, got: {err_ungrouped}"
        );

        // 3. P1-3: TRIM(s) trims ASCII space only (matching BTRIM) and supports 2-arg TRIM(s, chars).
        assert_eq!(
            query_rows(&engine, "SELECT TRIM(' \ta '), TRIM('xxabcxx', 'x')"),
            vec![vec![Value::text("\ta"), Value::text("abc")]],
            "{storage:?}: TRIM ASCII-space default and 2-arg form"
        );

        // 4. P1-4: UNION with multi-row VALUES (NULL), (<non-null>) must unify types cleanly.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT x FROM (SELECT 1 AS x UNION VALUES (NULL), (1.5)) s ORDER BY x NULLS FIRST"
            ),
            vec![
                vec![Value::Null],
                vec![Value::Decimal(rizzdb_core::Decimal::new(10, 1).unwrap())],
                vec![Value::Decimal(rizzdb_core::Decimal::new(15, 1).unwrap())],
            ],
            "{storage:?}: SELECT 1 UNION VALUES (NULL), (1.5)"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT x FROM (SELECT NULL AS x UNION VALUES (NULL), ('hello')) s ORDER BY x NULLS FIRST"
            ),
            vec![vec![Value::Null], vec![Value::text("hello")]],
            "{storage:?}: SELECT NULL UNION VALUES (NULL), ('hello')"
        );

        // 5. P1-5: Correlated `(ARRAY(SELECT ...))::type[]` inside WHERE and CASE.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT t.id, \
                        CASE WHEN t.id > 0 THEN (ARRAY(SELECT u.val FROM u WHERE u.id = t.u_id))::int[] END \
                 FROM t \
                 WHERE ((ARRAY(SELECT u.val FROM u WHERE u.id = t.u_id))::int[]) IS NOT NULL \
                 ORDER BY t.id"
            ),
            vec![
                vec![
                    Value::Int64(1),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Int32,
                            "{10}"
                        )
                        .unwrap()
                    ),
                ],
                vec![
                    Value::Int64(2),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Int32,
                            "{20}"
                        )
                        .unwrap()
                    ),
                ],
                vec![
                    Value::Int64(3),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Int32,
                            "{10}"
                        )
                        .unwrap()
                    ),
                ],
            ],
            "{storage:?}: correlated ARRAY(SELECT ...)::int[] inside WHERE and CASE"
        );

        // 6. P1-6: Mixed-numeric ANY/ALL array comparisons.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT 1 = ANY(ARRAY(SELECT 1.5)), 1 = ANY(ARRAY(SELECT 1.0)), \
                        1 < ALL(ARRAY(SELECT 1.5))"
            ),
            vec![vec![
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true)
            ]],
            "{storage:?}: mixed-numeric ANY/ALL comparisons"
        );

        // 7. P1-7: Grouped-join column resolution rejects non-existent qualified columns and
        //    ambiguous unqualified columns.
        execute_sql(&engine, "CREATE TABLE ga (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE gb (id BIGINT PRIMARY KEY, y BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE gc (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
        execute_sql(&engine, "INSERT INTO ga VALUES (1, 10)").unwrap();
        execute_sql(&engine, "INSERT INTO gb VALUES (1, 20)").unwrap();
        execute_sql(&engine, "INSERT INTO gc VALUES (1, 30)").unwrap();
        assert!(
            execute_sql(
                &engine,
                "SELECT gb.x + 0, COUNT(*) FROM ga JOIN gb ON ga.id = gb.id GROUP BY x"
            )
            .is_err(),
            "{storage:?}: gb.x does not exist and must not resolve to ga.x"
        );
        assert!(
            execute_sql(
                &engine,
                "SELECT ga.x, gc.x, x + 1, COUNT(*) FROM ga JOIN gc ON ga.id = gc.id GROUP BY ga.x, gc.x"
            )
            .is_err(),
            "{storage:?}: unqualified x under GROUP BY ga.x, gc.x must error as ambiguous"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT ga.x + 1, COUNT(*) FROM ga JOIN gb ON ga.id = gb.id GROUP BY x"
            ),
            vec![vec![Value::Int64(11), Value::Int64(1)]],
            "{storage:?}: valid ga.x under GROUP BY x (only in ga)"
        );

        // 8. P1-8: Correlated and subquery LIMIT/OFFSET expressions.
        execute_sql(
            &engine,
            "CREATE TABLE lim_t (id BIGINT PRIMARY KEY, n BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO lim_t VALUES (1, 1), (2, 0)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT lim_t.id, (SELECT u.val FROM u ORDER BY u.id LIMIT lim_t.n) \
                 FROM lim_t ORDER BY lim_t.id"
            ),
            vec![
                vec![Value::Int64(1), Value::Int64(10)],
                vec![Value::Int64(2), Value::Null],
            ],
            "{storage:?}: correlated LIMIT outer column"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT u.val FROM u ORDER BY u.id LIMIT (SELECT 1)"
            ),
            vec![vec![Value::Int64(10)]],
            "{storage:?}: scalar subquery in LIMIT"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT u.val FROM u ORDER BY u.id LIMIT (SELECT 1) OFFSET (SELECT 1)"
            ),
            vec![vec![Value::Int64(20)]],
            "{storage:?}: scalar subqueries in LIMIT and OFFSET"
        );
    }
}

#[test]
fn sql_array_cast_bounds_limit_subqueries_branch_coercion_and_fts_aliases() {
    use rizzdb_txn::RowStorage;

    let mut deep_sql = String::from("SELECT 1 = ANY(ARRAY[1]");
    for _ in 0..2_000 {
        deep_sql.push_str("::int[]");
    }
    deep_sql.push(')');

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(
                0x6410 + if storage == RowStorage::Column { 1 } else { 0 },
            )),
            EngineConfig {
                row_storage: storage,
                wal_preallocation: rizzdb_txn::WalPreallocation::Off,
                ..EngineConfig::default()
            },
        )
        .unwrap();

        // 1. Chained `::int[]` casts in quantified ANY/ALL array literals must be rejected by
        //    parser chain/height limits without stack overflow.
        assert!(
            execute_sql(&engine, &deep_sql).is_err(),
            "{storage:?}: deep chained ::int[] casts in ANY(ARRAY[...]) must fail cleanly"
        );

        execute_sql(&engine, "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
        execute_sql(&engine, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").unwrap();

        // 2. Derived tables and CTEs with outer subquery LIMIT/OFFSET must preserve LIMIT/OFFSET.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT * FROM (SELECT id, v FROM t) sub ORDER BY id LIMIT (SELECT 1)"
            ),
            vec![vec![Value::Int64(1), Value::Int64(10)]],
            "{storage:?}: pass_through derived table LIMIT subquery"
        );
        assert_eq!(
            query_rows(
                &engine,
                "WITH c AS (SELECT id, v FROM t) SELECT * FROM c ORDER BY id OFFSET (SELECT 2)"
            ),
            vec![vec![Value::Int64(3), Value::Int64(30)]],
            "{storage:?}: pass_through CTE OFFSET subquery"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id, v + 1 AS v2 FROM (SELECT id, v FROM t) sub ORDER BY id LIMIT (SELECT 1)"
            ),
            vec![vec![Value::Int64(1), Value::Int64(11)]],
            "{storage:?}: flatten_derived_select LIMIT subquery"
        );

        // 3. Mixed Int64 + Decimal branch coercion in CASE/COALESCE/GREATEST and JOIN ON.
        let half_rows = query_rows(
            &engine,
            "SELECT CASE WHEN true THEN 1 ELSE 1.5 END / 2 = 0.5, \
                    COALESCE(1, 1.5) / 2 = 0.5, \
                    GREATEST(1, 0.5) / 2 = 0.5",
        );
        assert_eq!(
            half_rows,
            vec![vec![
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
            ]],
            "{storage:?}: mixed Int64+Decimal branch division must equal 0.5 (not truncate to 0)"
        );
        execute_sql(&engine, "CREATE TABLE ja (x BIGINT PRIMARY KEY)").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE jb (id BIGINT PRIMARY KEY, y DOUBLE PRECISION)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO ja VALUES (1)").unwrap();
        execute_sql(&engine, "INSERT INTO jb VALUES (1, 2.0)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT ja.x, jb.y FROM ja JOIN jb ON COALESCE(ja.x, jb.y) / 2 = 0.5"
            ),
            vec![vec![Value::Int64(1), Value::float(2.0)]],
            "{storage:?}: JOIN ON branch coercion for Int64 + Float64"
        );

        // 4. Non-subquery non-foldable LIMIT/OFFSET column expressions must error.
        assert!(
            execute_sql(&engine, "SELECT id FROM t LIMIT id").is_err(),
            "{storage:?}: LIMIT col must be rejected"
        );
        assert!(
            execute_sql(&engine, "SELECT id FROM t OFFSET bogus_col").is_err(),
            "{storage:?}: OFFSET bogus_col must be rejected"
        );

        // 5. Direct vectorized aggregate projection must reject ambiguous GROUP BY columns.
        execute_sql(
            &engine,
            "CREATE TABLE aa (id BIGINT PRIMARY KEY, x BIGINT, v BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE ab (id BIGINT PRIMARY KEY, x BIGINT, w BIGINT)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO aa VALUES (1, 1, 10)").unwrap();
        execute_sql(&engine, "INSERT INTO ab VALUES (1, 2, 10)").unwrap();
        assert!(
            execute_sql(
                &engine,
                "SELECT x, SUM(aa.v + 1) FROM aa JOIN ab ON aa.v = ab.w GROUP BY aa.x, ab.x"
            )
            .is_err(),
            "{storage:?}: ambiguous x in SELECT with GROUP BY aa.x, ab.x"
        );
        assert!(
            execute_sql(
                &engine,
                "SELECT SUM(aa.v + 1) FROM aa JOIN ab ON aa.v = ab.w GROUP BY aa.x, ab.x ORDER BY x"
            )
            .is_err(),
            "{storage:?}: ambiguous x in ORDER BY with GROUP BY aa.x, ab.x"
        );

        // 6. Correlated subqueries inside SUM/AVG on empty outer rows or untaken CASE branches.
        execute_sql(&engine, "CREATE TABLE ca (id BIGINT PRIMARY KEY, k BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE cb (k BIGINT PRIMARY KEY, v BIGINT)").unwrap();
        execute_sql(&engine, "INSERT INTO ca VALUES (1, 10)").unwrap();
        execute_sql(&engine, "INSERT INTO cb VALUES (10, 100)").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT SUM((SELECT cb.v FROM cb WHERE cb.k = ca.k)) FROM ca WHERE ca.id < 0"
            ),
            vec![vec![Value::Null]],
            "{storage:?}: SUM of correlated subquery on empty outer set"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT SUM(CASE WHEN ca.id = 999 THEN (SELECT cb.v FROM cb WHERE cb.k = ca.k) END) FROM ca"
            ),
            vec![vec![Value::Null]],
            "{storage:?}: SUM of untaken correlated CASE branch"
        );

        // 7. EXP and POWER accept PostgreSQL NaN and Infinity float inputs.
        let fp = query_rows(
            &engine,
            "SELECT EXP('NaN'::float8), EXP('Infinity'::float8), \
                    POWER('NaN'::float8, 2), POWER('Infinity'::float8, 2), \
                    POWER(-2.0, 'Infinity'::float8)",
        );
        assert_eq!(fp.len(), 1);
        assert!(matches!(fp[0][0], Value::Float64(f) if f.get().is_nan()));
        assert_eq!(fp[0][1], Value::float(f64::INFINITY));
        assert!(matches!(fp[0][2], Value::Float64(f) if f.get().is_nan()));
        assert_eq!(fp[0][3], Value::float(f64::INFINITY));
        assert_eq!(fp[0][4], Value::float(f64::INFINITY));

        // 8. FTS pushdown supports GROUP BY and HAVING output aliases.
        execute_sql(
            &engine,
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, category TEXT, body TEXT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE FULLTEXT INDEX idx_docs_body ON docs (body)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO docs VALUES (1, 'db', 'rust database'), (2, 'db', 'rust query'), (3, 'ui', 'rust web')",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT category AS cat, COUNT(*) AS cnt FROM docs \
                 WHERE fts_match('rust') GROUP BY cat ORDER BY cat"
            ),
            vec![
                vec![Value::text("db"), Value::Int64(2)],
                vec![Value::text("ui"), Value::Int64(1)],
            ],
            "{storage:?}: FTS pushdown GROUP BY SELECT alias"
        );

        // 9. Empty ARRAY[] preserves lhs binding/evaluation errors and matches PG NULL semantics.
        assert!(
            execute_sql(
                &engine,
                "SELECT nonexistent_col = ANY(ARRAY[]::int[]) FROM t"
            )
            .is_err(),
            "{storage:?}: unknown lhs column with empty ARRAY[] must error"
        );
        assert!(
            execute_sql(&engine, "SELECT (1 / 0) = ANY(ARRAY[]::int[])").is_err(),
            "{storage:?}: division by zero in lhs with empty ARRAY[] must error"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT NULL = ANY(ARRAY[]::int[]), NULL <> ALL(ARRAY[]::int[])"
            ),
            vec![vec![Value::Bool(false), Value::Bool(true)]],
            "{storage:?}: NULL ANY/ALL empty ARRAY[] semantics"
        );
    }
}

/// Flattening nested derived tables keeps each composed expression within the tree height limit
/// and does not repeat an inner item into every outer reference level after level (docs/internals/query-execution.md):
/// a tall chain and a doubling chain both run, by materializing where flattening would not fit.
#[test]
fn flattening_nested_derived_tables_stays_within_the_tree_limits() {
    let engine = Engine::create(Arc::new(SimVfs::new(0)), EngineConfig::default()).unwrap();
    // Four levels of 100 additions: each level fits, composed they would be ~400 high.
    let mut tall = String::from("(SELECT 1 AS x)");
    for _ in 0..4 {
        tall = format!("(SELECT x{} AS x FROM {tall} d)", " + 1".repeat(100));
    }
    let rows = query_rows(&engine, &format!("SELECT * FROM {tall} z"));
    assert_eq!(rows, vec![vec![Value::Int32(401)]]);

    // Thirty levels of `x + x`: flattened in full this is 2^30 nodes.
    execute_sql(&engine, "CREATE TABLE k (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO k VALUES (1, 1)").unwrap();
    let mut doubling = String::from("(SELECT x FROM k WHERE id = 1)");
    for _ in 0..30 {
        doubling = format!("(SELECT x + x AS x FROM {doubling} d)");
    }
    let rows = query_rows(&engine, &format!("SELECT x FROM {doubling} z"));
    assert_eq!(rows, vec![vec![Value::Int64(1 << 30)]]);
}

/// A string literal among typed `COALESCE` / `CASE` branches takes their type (PostgreSQL's
/// `unknown` resolution), so the described type and every value agree; a literal that does not
/// parse as that type fails like a cast, and `regclass` of a missing name fails.
#[test]
fn string_literal_branches_take_the_type_of_their_siblings() {
    let engine = Engine::create(Arc::new(SimVfs::new(7710)), EngineConfig::default()).unwrap();
    execute_sql(&engine, "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT)").unwrap();
    execute_sql(&engine, "INSERT INTO t VALUES (1, NULL), (2, 5)").unwrap();
    for (sql, want) in [
        ("SELECT coalesce('2', 1)", Value::Int32(2)),
        (
            "SELECT coalesce(NULL, '2.5', 1.5)",
            Value::decimal(25, 1).unwrap(),
        ),
        ("SELECT coalesce('x', 'y')", Value::text("x")),
        (
            "SELECT CASE WHEN 1 = 1 THEN '7' ELSE 1 END",
            Value::Int32(7),
        ),
        (
            "SELECT coalesce(a, '9') FROM t WHERE id = 1",
            Value::Int64(9),
        ),
    ] {
        assert_eq!(query_rows(&engine, sql), vec![vec![want.clone()]], "{sql}");
        let prep = rizzdb_query::prepare_sql(sql).unwrap();
        let cols = prep
            .describe(&engine.begin_read_only())
            .unwrap()
            .columns
            .unwrap();
        assert!(cols[0].1.admits(&want), "{sql}: described {:?}", cols[0].1);
    }
    for sql in [
        "SELECT coalesce('abc', 1)",
        "SELECT coalesce('abc', a) FROM t",
        "SELECT CASE WHEN id > 0 THEN 'abc' ELSE a END FROM t",
        "SELECT 'no_such_table'::regclass",
    ] {
        assert!(execute_sql(&engine, sql).is_err(), "{sql}");
    }
}

/// Each value of an expression has the type its description states (docs/internals/sql-and-types.md, ADR-0062); every
/// statement here also runs under the type and value agreement oracle.
#[test]
fn typed_expressions_return_values_of_their_described_type() {
    let engine = Engine::create(Arc::new(SimVfs::new(7720)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE d (id BIGINT PRIMARY KEY, p NUMERIC(10, 2), q NUMERIC(12, 4), t TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO d VALUES (1, 1.50, 2.2500, '1.5'), (2, 2.25, 0.1250, '2.25'), (3, NULL, 3.0000, '3')",
    )
    .unwrap();
    let dec = |units: i128, scale: u8| Value::decimal(units, scale).unwrap();
    for (sql, want) in [
        // AVG has one scale, `max(s, 16)` within the input's integer digits.
        (
            "SELECT AVG(p) FROM d",
            vec![vec![dec(18_750_000_000_000_000, 16)]],
        ),
        // Bare `::numeric`: text has 16 places, a decimal keeps its type, an integer scale 0.
        (
            "SELECT SUM(t::numeric) FROM d",
            vec![vec![dec(67_500_000_000_000_000, 16)]],
        ),
        (
            "SELECT p::numeric FROM d WHERE id = 1",
            vec![vec![dec(150, 2)]],
        ),
        (
            "SELECT id::numeric FROM d WHERE id = 3",
            vec![vec![dec(3, 0)]],
        ),
        // Decimal branches of different scales carry the common scale.
        (
            "SELECT CASE WHEN id = 1 THEN p ELSE q END FROM d ORDER BY id",
            vec![
                vec![dec(15_000, 4)],
                vec![dec(1_250, 4)],
                vec![dec(30_000, 4)],
            ],
        ),
        (
            "SELECT SUM(COALESCE(p, q)) FROM d",
            vec![vec![dec(67_500, 4)]],
        ),
        // `NULLIF` with an untyped literal compares as the typed operand.
        (
            "SELECT NULLIF(p, '1.50') FROM d ORDER BY id",
            vec![vec![Value::Null], vec![dec(225, 2)], vec![Value::Null]],
        ),
    ] {
        assert_eq!(query_rows(&engine, sql), want, "{sql}");
        let prep = rizzdb_query::prepare_sql(sql).unwrap();
        let cols = prep
            .describe(&engine.begin_read_only())
            .unwrap()
            .columns
            .unwrap();
        for v in want.iter().flatten().filter(|v| **v != Value::Null) {
            assert!(
                cols[0].1.admits(v),
                "{sql}: described {:?}, value {v:?}",
                cols[0].1
            );
        }
    }
    // Typed branches with no common type fail when bound, as in PostgreSQL.
    for sql in [
        "SELECT CASE WHEN id = 1 THEN p ELSE t END FROM d",
        "SELECT COALESCE(id, true) FROM d",
        "SELECT GREATEST(1.5::float8, t) FROM d",
    ] {
        let err = execute_sql(&engine, sql).unwrap_err();
        assert!(
            err.to_string().contains("cannot be matched"),
            "{sql}: {err:?}"
        );
    }
}
