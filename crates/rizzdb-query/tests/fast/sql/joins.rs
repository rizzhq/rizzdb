use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, StreamItem, execute_sql, execute_sql_in_txn, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

#[test]
fn eshop_three_way_joins_and_all_join_kinds_in_sql() {
    let vfs = Arc::new(SimVfs::new(3402));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    for ddl in [
        "CREATE TABLE customers (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE orders (id BIGINT PRIMARY KEY, customer_id BIGINT NOT NULL, status TEXT NOT NULL)",
        "CREATE TABLE products (id BIGINT PRIMARY KEY, category TEXT NOT NULL)",
        "CREATE TABLE order_lines (id BIGINT PRIMARY KEY, order_id BIGINT NOT NULL, product_id BIGINT NOT NULL, amount BIGINT NOT NULL)",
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
        execute_sql(&engine, "CREATE TABLE d (id BIGINT PRIMARY KEY, k BIGINT)").unwrap();
        execute_sql(&engine, "CREATE TABLE f (id BIGINT PRIMARY KEY, k BIGINT)").unwrap();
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

/// A small join side against a table joined on its primary key reads that table
/// by key; the results equal the ones computed here (inner either way round, `LEFT` with missing
/// and `NULL` keys, duplicate keys, and more keys than the lookup cap, which scans as usual).
#[test]
fn small_side_joins_on_a_primary_key_read_by_key() {
    let vfs = Arc::new(SimVfs::new(6001));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE sales (id BIGINT PRIMARY KEY, item_id BIGINT, qty BIGINT NOT NULL)",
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

/// An aggregate over a join streams the probe side batch by batch; the
/// result equals the aggregate computed here, whichever side is the build side, for inner and
/// left joins, `i64` and text keys, `NULL` and unmatched keys and duplicate build keys.
#[test]
fn aggregates_over_streamed_joins_match_brute_force() {
    let vfs = Arc::new(SimVfs::new(6201));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE cats (id BIGINT PRIMARY KEY, name TEXT NOT NULL, code TEXT)",
        "CREATE TABLE lines (id BIGINT PRIMARY KEY, cat_id BIGINT, code TEXT, qty BIGINT NOT NULL)",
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
    let lines: Vec<String> = (0..3_500_i64)
        .map(|l| {
            let cat = cat_of(l).map_or("NULL".to_owned(), |c| c.to_string());
            format!("({l}, {cat}, 'k{}', {})", l % 9, l % 5 + 1)
        })
        .collect();
    execute_sql(
        &engine,
        &format!("INSERT INTO lines VALUES {}", lines.join(", ")),
    )
    .unwrap();

    // Inner, both join orders: units per category name.
    let mut inner = std::collections::BTreeMap::new();
    let mut left_nulls = (0_i64, 0_i64);
    for l in 0..3_500_i64 {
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
    for l in 0..3_500_i64 {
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

#[test]
fn limit_pk_lookup_join_handles_chained_joins_order_by_offset_and_tight_budget() {
    let vfs = Arc::new(SimVfs::new(6042));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for ddl in [
        "CREATE TABLE products (id BIGINT PRIMARY KEY, sku TEXT NOT NULL, pad TEXT NOT NULL) WITH (storage = 'column')",
        "CREATE TABLE warehouses (id BIGINT PRIMARY KEY, code TEXT NOT NULL)",
        "CREATE TABLE movements (id BIGINT PRIMARY KEY, product_id BIGINT, warehouse_id BIGINT, qty BIGINT NOT NULL) WITH (storage = 'column')",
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
    let inner_rows = super::under(pool.statement(), |st| {
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
            &engine,
            "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 JOIN products p ON p.id = m.product_id \
                 JOIN warehouses w ON w.id = m.warehouse_id \
                 ORDER BY m.id DESC LIMIT 15 OFFSET 5",
            st,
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
    let left_rows = super::under(pool.statement(), |st| {
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
            &engine,
            "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 LEFT JOIN products p ON p.id = m.product_id \
                 LEFT JOIN warehouses w ON w.id = m.warehouse_id \
                 ORDER BY m.id DESC LIMIT 5",
            st,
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
    let flipped_rows = super::under(pool.statement(), |st| {
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
            &engine,
            "SELECT m.id, p.sku \
                 FROM products p \
                 JOIN movements m ON p.id = m.product_id \
                 ORDER BY m.id DESC LIMIT 5",
            st,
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
    let filtered_rows = super::under(pool.statement(), |st| {
        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
            &engine,
            "SELECT m.id, p.sku, w.code \
                 FROM movements m \
                 JOIN products p ON p.id = m.product_id \
                 JOIN warehouses w ON w.id = m.warehouse_id \
                 WHERE m.warehouse_id = 3 \
                 ORDER BY m.id DESC LIMIT 4",
            st,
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
fn slow_limit_pk_lookup_join_and_key_lookup_evaluate_residual_filters() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(7178));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
        for ddl in [
            format!(
                "CREATE TABLE accounts (id BIGINT PRIMARY KEY, handle TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE profiles (user_id BIGINT PRIMARY KEY, status TEXT NOT NULL, tier TEXT NOT NULL, pad TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE regions (id BIGINT PRIMARY KEY, active BOOL NOT NULL, code TEXT NOT NULL) WITH (storage = '{storage}')"
            ),
            format!(
                "CREATE TABLE events (id BIGINT PRIMARY KEY, account_id BIGINT NOT NULL, region_id BIGINT NOT NULL) WITH (storage = '{storage}')"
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
        let dense = super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
                &engine,
                "SELECT a.id, a.handle, p.tier \
                     FROM accounts a \
                     JOIN profiles p ON p.user_id = a.id \
                     WHERE p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 10 OFFSET 5",
                st,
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
        let sparse = super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
                &engine,
                "SELECT a.id, p.status \
                     FROM accounts a \
                     JOIN profiles p ON p.user_id = a.id \
                     WHERE p.tier = 'vip' AND p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 12",
                st,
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
        let left_on = super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
                &engine,
                "SELECT a.id, p.status \
                     FROM accounts a \
                     LEFT JOIN profiles p ON p.user_id = a.id AND p.status = 'active' \
                     ORDER BY a.id ASC LIMIT 12",
                st,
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
        let chained = super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
                &engine,
                "SELECT e.id, p.tier, r.code \
                     FROM events e \
                     JOIN profiles p ON p.user_id = e.account_id \
                     JOIN regions r ON r.id = e.region_id \
                     WHERE p.status = 'active' AND r.active = true \
                     ORDER BY e.id DESC LIMIT 8",
                st,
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
        let cte_lookup = super::under(pool.statement(), |st| {
            let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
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
                st,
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

/// Join predicates pushed down across 2-way, 3-way, INNER, and LEFT joins after `DROP COLUMN`
/// must remap positional join columns to physical `ColumnId`s instead of filtering dropped slots.
#[test]
fn join_filter_pushdown_after_drop_column() {
    for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(711)),
            EngineConfig {
                row_storage: storage,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE a (id BIGINT PRIMARY KEY, y BIGINT NOT NULL, z BIGINT NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE b (id BIGINT PRIMARY KEY, drop_me BIGINT NOT NULL, tag TEXT NOT NULL)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pad1 BIGINT NOT NULL, pad2 BIGINT NOT NULL, score BIGINT NOT NULL)",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO a VALUES (1, 5, 99), (2, 10, 5)").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO b VALUES (1, 100, 'alpha'), (2, 200, 'beta')",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO c VALUES (1, 1, 2, 10), (2, 3, 4, 20)").unwrap();

        execute_sql(&engine, "ALTER TABLE a DROP COLUMN y").unwrap();
        execute_sql(&engine, "ALTER TABLE b DROP COLUMN drop_me").unwrap();
        execute_sql(&engine, "ALTER TABLE c DROP COLUMN pad1").unwrap();
        execute_sql(&engine, "ALTER TABLE c DROP COLUMN pad2").unwrap();

        // 1. WHERE filter on left table's post-drop column `a.z = 5` must match id=2 (not id=1
        //    whose dropped slot `y` held 5).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a.id, a.z, b.tag FROM a JOIN b ON a.id = b.id WHERE a.z = 5"
            ),
            vec![vec![Value::Int64(2), Value::Int64(5), Value::text("beta")]],
            "[{storage:?}] INNER JOIN WHERE a.z = 5"
        );

        // 2. WHERE filter on right table's post-drop column `b.tag = 'alpha'`.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a.id, a.z, b.tag FROM a JOIN b ON a.id = b.id WHERE b.tag = 'alpha'"
            ),
            vec![vec![
                Value::Int64(1),
                Value::Int64(99),
                Value::text("alpha")
            ]],
            "[{storage:?}] INNER JOIN WHERE b.tag = 'alpha'"
        );

        // 3. LEFT JOIN with extra ON predicate on right table (`b.tag = 'beta'`) and WHERE on
        //    left table (`a.z >= 5`).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a.id, b.tag \
                 FROM a LEFT JOIN b ON a.id = b.id AND b.tag = 'beta' \
                 WHERE a.z >= 5 \
                 ORDER BY a.id ASC"
            ),
            vec![
                vec![Value::Int64(1), Value::Null],
                vec![Value::Int64(2), Value::text("beta")],
            ],
            "[{storage:?}] LEFT JOIN ON/WHERE pushdown after DROP COLUMN"
        );

        // 4. 3-way JOIN pushing predicates across two Join nodes onto tables with 1 and 2 dropped
        //    columns respectively.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a.id, a.z, b.tag, c.score \
                 FROM a JOIN b ON a.id = b.id JOIN c ON b.id = c.id \
                 WHERE a.z = 5 AND c.score = 20"
            ),
            vec![vec![
                Value::Int64(2),
                Value::Int64(5),
                Value::text("beta"),
                Value::Int64(20),
            ]],
            "[{storage:?}] 3-way JOIN filter pushdown after DROP COLUMN"
        );
    }
}

/// Independent nested-loop join oracle over `l` and `r` rows (no hashing, no side swap).
fn oracle_join(
    kind: &str,
    left: &[Vec<Value>],
    right: &[Vec<Value>],
    keys: &[usize],
    theta: bool,
) -> Vec<Vec<Value>> {
    let mut out = Vec::new();
    for l in left {
        let mut matched = false;
        for r in right {
            let keys_ok = keys
                .iter()
                .all(|&k| l[k] != Value::Null && r[k] != Value::Null && l[k] == r[k]);
            let theta_ok =
                !theta || matches!((l[3].as_i64(), r[3].as_i64()), (Some(a), Some(b)) if a < b);
            if !(keys_ok && theta_ok) {
                continue;
            }
            matched = true;
            match kind {
                "JOIN" | "LEFT JOIN" => out.push(l.iter().chain(r).cloned().collect()),
                _ => break,
            }
        }
        match kind {
            "LEFT JOIN" if !matched => {
                let mut padded = l.clone();
                padded.resize(8, Value::Null);
                out.push(padded);
            }
            "LEFT SEMI JOIN" if matched => out.push(l.clone()),
            "LEFT ANTI JOIN" if !matched => out.push(l.clone()),
            _ => {}
        }
    }
    out
}

#[test]
fn randomized_joins_match_nested_loop_oracle() {
    use rand::{RngExt, SeedableRng};
    rizzdb_model::seed::for_each_seed(4, |seed| {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
        let engine = Engine::create(Arc::new(SimVfs::new(seed)), EngineConfig::default()).unwrap();
        for t in ["l", "r"] {
            execute_sql(
                &engine,
                &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, k1 BIGINT, k2 TEXT, v BIGINT)"),
            )
            .unwrap();
            let n = rng.random_range(0..25_i64);
            for id in 0..n {
                let null = |rng: &mut rand_chacha::ChaCha8Rng, s: String| {
                    if rng.random_bool(0.2) {
                        "NULL".to_owned()
                    } else {
                        s
                    }
                };
                let k1 = rng.random_range(0..5).to_string();
                let k1 = null(&mut rng, k1);
                let k2 = format!("'{}'", ["a", "b", "c"][rng.random_range(0..3)]);
                let k2 = null(&mut rng, k2);
                let v = rng.random_range(-5..=5).to_string();
                let v = null(&mut rng, v);
                execute_sql(
                    &engine,
                    &format!("INSERT INTO {t} VALUES ({id}, {k1}, {k2}, {v})"),
                )
                .unwrap();
            }
        }
        let l_rows = query_rows(&engine, "SELECT id, k1, k2, v FROM l");
        let r_rows = query_rows(&engine, "SELECT id, k1, k2, v FROM r");
        for kind in ["JOIN", "LEFT JOIN", "LEFT SEMI JOIN", "LEFT ANTI JOIN"] {
            for keys in [vec![1], vec![1, 2], vec![]] {
                for theta in [false, true] {
                    let mut on: Vec<String> = keys
                        .iter()
                        .map(|&k| {
                            let c = ["id", "k1", "k2", "v"][k];
                            format!("l.{c} = r.{c}")
                        })
                        .collect();
                    if theta {
                        on.push("l.v < r.v".to_owned());
                    }
                    if on.is_empty() {
                        on.push("1 = 1".to_owned());
                    }
                    let cols = if kind.contains("SEMI") || kind.contains("ANTI") {
                        "l.id, l.k1, l.k2, l.v"
                    } else {
                        "l.id, l.k1, l.k2, l.v, r.id, r.k1, r.k2, r.v"
                    };
                    let sql = format!("SELECT {cols} FROM l {kind} r ON {}", on.join(" AND "));
                    let mut got = query_rows(&engine, &sql);
                    let mut exp = oracle_join(kind, &l_rows, &r_rows, &keys, theta);
                    got.sort();
                    exp.sort();
                    assert_eq!(got, exp, "RIZZDB_SEED={seed} {sql}");
                }
            }
        }
    });
}

#[test]
fn join_build_side_is_charged_to_the_query_memory_pool() {
    let engine = Engine::create(Arc::new(SimVfs::new(3302)), EngineConfig::default()).unwrap();
    // Distinct payloads past the bytes a query runs uncharged.
    let big = "x".repeat(2048);
    for t in ["a", "b"] {
        execute_sql(
            &engine,
            &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)"),
        )
        .unwrap();
        let values: Vec<String> = (0..500).map(|i| format!("({i}, '{i}{big}')")).collect();
        execute_sql(
            &engine,
            &format!("INSERT INTO {t} VALUES {}", values.join(", ")),
        )
        .unwrap();
    }
    let sql = "SELECT a.id, b.payload FROM a JOIN b ON a.id = b.id";
    let pool = rizzdb_query::QueryMemoryPool::new(64 * 1024);
    let ro = engine.begin_read_only();
    let err = pool
        .statement()
        .run(&ro, || rizzdb_query::execute_sql_query(&ro, sql))
        .unwrap_err();
    drop(ro);
    assert!(
        matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(pool.used(), 0, "charges are refunded on error");
    assert_eq!(query_rows(&engine, sql).len(), 500);
}

/// The server streams statements through `PreparedSql::stream_query`; a join with aggregates
/// must answer there as it does through `execute_sql`.
#[test]
fn streamed_join_aggregates_match_materialized_results() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x5a91)), EngineConfig::default()).unwrap();
    for sql in [
        "CREATE TABLE j1 (id BIGINT PRIMARY KEY, g BIGINT)",
        "CREATE TABLE j2 (id BIGINT PRIMARY KEY, h BIGINT)",
        "INSERT INTO j1 VALUES (1, 1), (2, 1), (3, 2)",
        "INSERT INTO j2 VALUES (1, 5), (2, 6)",
    ] {
        execute_sql(&engine, sql).unwrap();
    }
    for (sql, want) in [
        (
            "SELECT COUNT(*) FROM j1 JOIN j2 ON j1.id = j2.id",
            vec![vec![Value::Int64(2)]],
        ),
        (
            "SELECT j1.g, SUM(j2.h) FROM j1 JOIN j2 ON j1.id = j2.id GROUP BY j1.g ORDER BY 1",
            vec![vec![Value::Int64(1), Value::Int64(11)]],
        ),
        (
            "SELECT COUNT(*) FROM j1 CROSS JOIN j2",
            vec![vec![Value::Int64(6)]],
        ),
        (
            "SELECT j1.id, j2.h FROM j1 LEFT JOIN j2 ON j1.id = j2.id ORDER BY 1 LIMIT 2",
            vec![
                vec![Value::Int64(1), Value::Int64(5)],
                vec![Value::Int64(2), Value::Int64(6)],
            ],
        ),
    ] {
        assert_eq!(query_rows(&engine, sql), want, "{sql}");
        let prepared = prepare_sql(sql).unwrap();
        let ro = engine.begin_read_only();
        let mut rows = Vec::new();
        prepared
            .stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(rb) = item {
                    rows.extend(rb.rows().map(|r| r.to_vec()));
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(rows, want, "{sql}");
    }
}

#[test]
fn pre_agg_join_late_pk_lookup_parity_spill_and_window_explain() {
    use rizzdb_query::{QueryMemoryPool, SqlResult, execute_sql_in_txn};

    for storage in ["column", "row"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(7310 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        // `dim` has a 1-col PK (eligible for PreAggJoin); `dim_nopk` is keyless/composite-PK
        // reference table with identical rows so we compare PreAggJoin against standard HashJoin!
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE dim (
                    id BIGINT PRIMARY KEY,
                    code TEXT NOT NULL,
                    grp BIGINT NOT NULL,
                    label TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE dim_ref (
                    id BIGINT NOT NULL,
                    code TEXT NOT NULL,
                    grp BIGINT NOT NULL,
                    label TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE fact (
                    seq BIGINT PRIMARY KEY,
                    dim_id BIGINT,
                    qty BIGINT NOT NULL,
                    rev BIGINT NOT NULL,
                    tag TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();

        let mut dim_vals = Vec::new();
        for i in 1_i64..=400 {
            let grp = (i % 4) + 1;
            dim_vals.push(format!("({i}, 'C{i:04}', {grp}, 'Item-{i}')"));
        }
        let dim_v = dim_vals.join(",");
        execute_sql(&e, &format!("INSERT INTO dim VALUES {dim_v}")).unwrap();
        execute_sql(&e, &format!("INSERT INTO dim_ref VALUES {dim_v}")).unwrap();

        let mut fact_vals = Vec::new();
        for s in 1_i64..=1_500 {
            // Mix valid FKs, NULL FKs, and dangling FKs (> 400) with high rev to exercise skipping.
            let dim_id = if s % 23 == 0 {
                "NULL".to_owned()
            } else if s % 17 == 0 {
                format!("{}", 500 + (s % 15))
            } else {
                format!("{}", ((s * 37) % 180) + 1)
            };
            let qty = (s % 7) + 1;
            let rev = if s % 17 == 0 {
                100_000
            } else {
                ((s * 53) % 40) * 100
            };
            let tag = if s % 3 == 0 { "promo" } else { "std" };
            fact_vals.push(format!("({s}, {dim_id}, {qty}, {rev}, '{tag}')"));
        }
        execute_sql(
            &e,
            &format!("INSERT INTO fact VALUES {}", fact_vals.join(",")),
        )
        .unwrap();
        e.checkpoint_flushing().unwrap();

        let queries: &[(&str, Option<&str>)] = &[
            // 1. Classic HTAP fact JOIN dim Top-N (dim on right).
            (
                "SELECT d.id, d.code, d.label, SUM(f.qty) AS units, SUM(f.rev) AS total_rev \
                 FROM fact f JOIN {d} d ON d.id = f.dim_id \
                 GROUP BY d.id, d.code, d.label \
                 ORDER BY total_rev DESC, d.id ASC LIMIT 10",
                Some("PreAggJoin dim on=(id) top_n=10"),
            ),
            // 2. Dim on left, fact on right, with OFFSET + LIMIT.
            (
                "SELECT d.id, d.grp, d.label, COUNT(*) AS cnt, SUM(f.rev) AS total_rev \
                 FROM {d} d JOIN fact f ON d.id = f.dim_id \
                 GROUP BY d.id, d.grp, d.label \
                 ORDER BY total_rev DESC, d.id DESC LIMIT 8 OFFSET 4",
                Some("PreAggJoin dim on=(id) top_n=12"),
            ),
            // 3. With WHERE on fact AND WHERE on dim (dangling + filtered dim rows skipped).
            (
                "SELECT d.id, d.code, SUM(f.rev) AS total_rev \
                 FROM fact f JOIN {d} d ON d.id = f.dim_id \
                 WHERE f.tag = 'promo' AND d.grp = 2 \
                 GROUP BY d.id, d.code \
                 ORDER BY total_rev DESC, d.id ASC LIMIT 12",
                Some("PreAggJoin dim on=(id) top_n=12"),
            ),
            // 4. With HAVING referencing aggregates and dim.pk.
            (
                "SELECT d.id, d.label, SUM(f.qty) AS units, SUM(f.rev) AS total_rev \
                 FROM fact f JOIN {d} d ON d.id = f.dim_id \
                 GROUP BY d.id, d.label \
                 HAVING SUM(f.rev) > 5000 AND d.id <= 150 \
                 ORDER BY total_rev DESC, d.id ASC LIMIT 15",
                Some("PreAggJoin dim on=(id) top_n=15"),
            ),
            // 5. General (non-Top-N) ORDER BY dim column with no LIMIT.
            (
                "SELECT d.id, d.label, SUM(f.qty) AS units \
                 FROM fact f JOIN {d} d ON d.id = f.dim_id \
                 WHERE f.seq <= 300 \
                 GROUP BY d.id, d.label \
                 ORDER BY d.label ASC",
                None,
            ),
            // 6. Empty dim match set (WHERE d.grp = 999).
            (
                "SELECT d.id, d.label, SUM(f.rev) AS total_rev \
                 FROM fact f JOIN {d} d ON d.id = f.dim_id \
                 WHERE d.grp = 999 \
                 GROUP BY d.id, d.label \
                 ORDER BY total_rev DESC LIMIT 5",
                Some("PreAggJoin dim on=(id) top_n=5"),
            ),
        ];

        for (tpl, want_plan) in queries {
            let q_idx = tpl.replace("{d}", "dim");
            let q_ref = tpl.replace("{d}", "dim_ref");
            assert_eq!(
                query_rows(&e, &q_idx),
                query_rows(&e, &q_ref),
                "storage={storage} mismatch on: {q_idx}"
            );
            if let Some(want) = want_plan {
                let plan_text = match execute_sql(&e, &format!("EXPLAIN {q_idx}")).unwrap() {
                    SqlResult::Explain(p) => p,
                    other => panic!("expected Explain, got {other:?}"),
                };
                assert!(
                    plan_text.contains(want),
                    "storage={storage} expected `{want}` in EXPLAIN for `{q_idx}`, got:\n{plan_text}"
                );
            }
        }

        // 7. Tight QueryMemoryPool spill equivalence for PreAggJoin Top-N.
        let spill_sql = "SELECT d.id, d.code, d.label, SUM(f.qty) AS units, SUM(f.rev) AS total_rev \
                         FROM fact f JOIN dim d ON d.id = f.dim_id \
                         GROUP BY d.id, d.code, d.label \
                         ORDER BY total_rev DESC, d.id ASC LIMIT 10";
        let expected = query_rows(&e, spill_sql);
        let pool = QueryMemoryPool::new(128 * 1024);
        let ro = e.begin_read_only();
        let spilled_rows = pool
            .statement()
            .run(&ro, || {
                rizzdb_query::execute_sql_query_with_stats(&ro, spill_sql)
            })
            .unwrap()
            .0
            .to_rows();
        drop(ro);
        assert_eq!(spilled_rows, expected, "storage={storage} spilled mismatch");
        assert_eq!(pool.used(), 0, "storage={storage} memory pool leak");

        // 8. Uncommitted own-write overlay (INSERT/UPDATE/DELETE in one txn).
        let mut rw = e.begin();
        execute_sql_in_txn(
            &mut rw,
            "INSERT INTO dim VALUES (501, 'C0501', 2, 'NewDim501')",
        )
        .unwrap();
        execute_sql_in_txn(
            &mut rw,
            "INSERT INTO dim_ref VALUES (501, 'C0501', 2, 'NewDim501')",
        )
        .unwrap();
        execute_sql_in_txn(&mut rw, "DELETE FROM dim WHERE id = 1").unwrap();
        execute_sql_in_txn(&mut rw, "DELETE FROM dim_ref WHERE id = 1").unwrap();
        let q1_idx = queries[0].0.replace("{d}", "dim");
        let q1_ref = queries[0].0.replace("{d}", "dim_ref");
        let a = match execute_sql_in_txn(&mut rw, &q1_idx).unwrap() {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        let b = match execute_sql_in_txn(&mut rw, &q1_ref).unwrap() {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        assert_eq!(a, b, "storage={storage} uncommitted overlay mismatch");
        rw.abort();

        // 9. Window join EXPLAIN reports `window=` when ordered index + PK lookup applies.
        let win_plan = match execute_sql(
            &e,
            "EXPLAIN SELECT f.seq, d.label FROM fact f JOIN dim d ON d.id = f.dim_id ORDER BY f.seq ASC LIMIT 5",
        )
        .unwrap()
        {
            SqlResult::Explain(p) => p,
            other => panic!("expected Explain, got {other:?}"),
        };
        assert!(
            win_plan.contains("window=5"),
            "storage={storage} expected window=5 in window join EXPLAIN, got:\n{win_plan}"
        );
    }
}

#[test]
fn star_schema_pre_agg_join_reagg_parity() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(9876)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE categories (
                    id BIGINT PRIMARY KEY,
                    name TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE products (
                    id BIGINT PRIMARY KEY,
                    category_id BIGINT NOT NULL,
                    price_cents BIGINT NOT NULL,
                    opt_val BIGINT,
                    in_stock BOOL NOT NULL,
                    flag BOOL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        // Duplicate category name across distinct PKs (1 and 3 both named 'Laptops') forces
        // Stage-2 algebraic re-aggregation to merge partial COUNT/SUM/MIN/MAX/BOOL_AND/BOOL_OR.
        execute_sql(
            &e,
            "INSERT INTO categories VALUES
                (1, 'Laptops'),
                (2, 'Audio'),
                (3, 'Laptops'),
                (4, 'Unused')",
        )
        .unwrap();
        let mut rows_sql = Vec::new();
        for id in 1..=48_i64 {
            let cid = match id % 4 {
                0 => 3,
                1 => 1,
                2 => 2,
                _ => 1,
            };
            let price = 10_000 + id * 500;
            // Make category 2 have all-NULL opt_val and flag to verify NULL preservation.
            let opt_val = if cid == 2 || id % 5 == 0 {
                "NULL".to_owned()
            } else {
                (id * 10).to_string()
            };
            let in_stock = id % 3 != 0;
            let flag = if cid == 2 {
                "NULL"
            } else if cid == 1 {
                "true"
            } else if id % 8 == 0 {
                "false"
            } else {
                "true"
            };
            rows_sql.push(format!(
                "({id}, {cid}, {price}, {opt_val}, {in_stock}, {flag})"
            ));
        }
        execute_sql(
            &e,
            &format!("INSERT INTO products VALUES {}", rows_sql.join(",")),
        )
        .unwrap();
        e.checkpoint_flushing().unwrap();

        let sql = "SELECT c.name, COUNT(*), COUNT(p.opt_val), SUM(p.opt_val), \
                   MIN(p.price_cents) / 100, MAX(p.price_cents) / 100, \
                   BOOL_AND(p.flag), BOOL_OR(p.flag) \
                   FROM products p JOIN categories c ON p.category_id = c.id \
                   GROUP BY c.name ORDER BY c.name ASC";
        let plan_text = match execute_sql(&e, &format!("EXPLAIN {sql}")).unwrap() {
            SqlResult::Explain(p) => p,
            other => panic!("expected Explain, got {other:?}"),
        };
        assert!(
            plan_text.contains("PreAggJoin categories on=(id) reagg"),
            "storage={storage} expected star-schema PreAggJoin reagg in EXPLAIN, got:\n{plan_text}"
        );

        // Cross-check against a query forced onto standard HashAggregate (via COUNT(DISTINCT ...),
        // which is non-decomposable without dim.pk in GROUP BY).
        let got = query_rows(&e, sql);
        let ref_sql = "SELECT c.name, COUNT(*), COUNT(p.opt_val), SUM(p.opt_val), \
                       MIN(p.price_cents) / 100, MAX(p.price_cents) / 100, \
                       BOOL_AND(p.flag), BOOL_OR(p.flag), COUNT(DISTINCT p.price_cents) \
                       FROM products p JOIN categories c ON p.category_id = c.id \
                       GROUP BY c.name ORDER BY c.name ASC";
        let ref_plan = match execute_sql(&e, &format!("EXPLAIN {ref_sql}")).unwrap() {
            SqlResult::Explain(p) => p,
            other => panic!("expected Explain, got {other:?}"),
        };
        assert!(
            ref_plan.contains("HashAggregate") && !ref_plan.contains("PreAggJoin"),
            "storage={storage} COUNT(DISTINCT) without dim.pk must fall back to HashAggregate, got:\n{ref_plan}"
        );
        let expected: Vec<Vec<Value>> = query_rows(&e, ref_sql)
            .into_iter()
            .map(|mut r| {
                r.pop();
                r
            })
            .collect();
        assert_eq!(
            got, expected,
            "storage={storage} star-schema reagg mismatch"
        );

        // Fact-only WHERE + HAVING + ORDER BY aggregate expression.
        let filtered_sql = "SELECT c.name, COUNT(*) AS cnt, MIN(p.price_cents) / 100 AS lo \
                            FROM products p JOIN categories c ON p.category_id = c.id \
                            WHERE p.in_stock = true \
                            GROUP BY c.name HAVING COUNT(*) > 5 ORDER BY cnt DESC, c.name ASC";
        let filtered_plan = match execute_sql(&e, &format!("EXPLAIN {filtered_sql}")).unwrap() {
            SqlResult::Explain(p) => p,
            other => panic!("expected Explain, got {other:?}"),
        };
        assert!(
            filtered_plan.contains("PreAggJoin categories on=(id) reagg"),
            "storage={storage} expected PreAggJoin reagg with fact filter, got:\n{filtered_plan}"
        );
        let got_filtered = query_rows(&e, filtered_sql);
        let ref_filtered: Vec<Vec<Value>> = query_rows(
            &e,
            "SELECT c.name, COUNT(*) AS cnt, MIN(p.price_cents) / 100 AS lo, COUNT(DISTINCT p.price_cents) \
             FROM products p JOIN categories c ON p.category_id = c.id \
             WHERE p.in_stock = true \
             GROUP BY c.name HAVING COUNT(*) > 5 ORDER BY cnt DESC, c.name ASC",
        )
        .into_iter()
        .map(|mut r| {
            r.pop();
            r
        })
        .collect();
        assert_eq!(
            got_filtered, ref_filtered,
            "storage={storage} filtered star-schema reagg mismatch"
        );

        // Uncommitted own-write overlay (renaming category 3 merges/splits groups live).
        let mut rw = e.begin();
        execute_sql_in_txn(
            &mut rw,
            "UPDATE categories SET name = 'Pro Laptops' WHERE id = 3",
        )
        .unwrap();
        execute_sql_in_txn(
            &mut rw,
            "INSERT INTO products VALUES (999, 4, 50000, 777, true, false)",
        )
        .unwrap();
        let a = match execute_sql_in_txn(&mut rw, sql).unwrap() {
            SqlResult::Query(rs) => rs.to_rows(),
            other => panic!("expected Query, got {other:?}"),
        };
        let b: Vec<Vec<Value>> = match execute_sql_in_txn(&mut rw, ref_sql).unwrap() {
            SqlResult::Query(rs) => rs
                .to_rows()
                .into_iter()
                .map(|mut r| {
                    r.pop();
                    r
                })
                .collect(),
            other => panic!("expected Query, got {other:?}"),
        };
        assert_eq!(a, b, "storage={storage} uncommitted reagg overlay mismatch");
        rw.abort();
    }
}

#[test]
fn pre_agg_join_avg_filtered_dims_and_multi_dim_star_parity() {
    use rizzdb_query::{SqlResult, execute_sql_in_txn};

    for storage in ["row", "column"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(9910 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE cats (
                    id BIGINT PRIMARY KEY,
                    name TEXT NOT NULL,
                    active BOOL NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE regions (
                    id BIGINT PRIMARY KEY,
                    code TEXT NOT NULL,
                    tier BIGINT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE sales (
                    id BIGINT PRIMARY KEY,
                    cat_id BIGINT,
                    region_id BIGINT,
                    price_int BIGINT,
                    price_dec DECIMAL(10, 2),
                    weight_f64 DOUBLE PRECISION,
                    promo BOOL NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_sales_cat ON sales USING ORDERED (cat_id)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_sales_reg ON sales USING ORDERED (region_id)",
        )
        .unwrap();

        // Duplicate dim names ('Laptops' for cat 1 and 3; 'EU' for region 1 and 3) force Stage-2
        // re-aggregation to merge partial (SUM, COUNT) pairs across multiple PKs.
        execute_sql(
            &e,
            "INSERT INTO cats VALUES
                (1, 'Laptops', true),
                (2, 'Audio', false),
                (3, 'Laptops', true),
                (4, 'Monitors', true),
                (5, 'Unused', true)",
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO regions VALUES
                (1, 'EU', 1),
                (2, 'US', 2),
                (3, 'EU', 1),
                (4, 'APAC', 3)",
        )
        .unwrap();

        // 400 fact rows (>= 4 * (5 * 4) = 80) trigger star-schema PreAggJoin for both 1-dim and 2-dim.
        let mut vals = Vec::new();
        for id in 1..=400_i64 {
            let cid = if id % 41 == 0 {
                "NULL".to_owned()
            } else {
                (((id - 1) % 4) + 1).to_string()
            };
            let rid = if id % 43 == 0 {
                "NULL".to_owned()
            } else {
                (((id / 4) % 4) + 1).to_string()
            };
            // Make cat 4 have all-NULL numeric columns to test all-NULL AVG groups, and include
            // large Int64 values near i64::MAX / 4 on two rows to test non-overflow i128 AVG.
            let (pi, pd, wf) = if id == 1 || id == 5 {
                (
                    "4000000000000000000".to_owned(),
                    "123.45".to_owned(),
                    "1.5".to_owned(),
                )
            } else if id == 9 {
                (
                    "4000000000000000000".to_owned(),
                    "678.90".to_owned(),
                    "2.5".to_owned(),
                )
            } else if ((id - 1) % 4) + 1 == 4 || id % 7 == 0 {
                ("NULL".to_owned(), "NULL".to_owned(), "NULL".to_owned())
            } else {
                let p = 1_000 + (id * 37) % 900;
                let dec = format!("{}.{:02}", p / 100, p % 100);
                let flt = format!("{}.25", (id % 20) + 1);
                (p.to_string(), dec, flt)
            };
            let promo = id % 3 == 0;
            vals.push(format!("({id}, {cid}, {rid}, {pi}, {pd}, {wf}, {promo})"));
        }
        execute_sql(&e, &format!("INSERT INTO sales VALUES {}", vals.join(","))).unwrap();
        e.checkpoint_flushing().unwrap();

        let assert_preagg_matches_hash =
            |tx_opt: Option<&mut rizzdb_txn::Txn>,
             tag: &str,
             select_prefix: &str,
             from_where_group: &str,
             order_by: &str,
             want_plan: &str| {
                let sql = format!("SELECT {select_prefix} {from_where_group} {order_by}");
                // Force HashJoin + HashAggregate reference via non-decomposable COUNT(DISTINCT id).
                let ref_sql = format!(
                    "SELECT {select_prefix}, COUNT(DISTINCT s.id) {from_where_group} {order_by}"
                );
                let (got, expected, plan_text) = match tx_opt {
                    None => {
                        let plan = match execute_sql(&e, &format!("EXPLAIN {sql}")).unwrap() {
                            SqlResult::Explain(p) => p,
                            other => panic!("expected Explain, got {other:?}"),
                        };
                        let got = query_rows(&e, &sql);
                        let exp: Vec<Vec<Value>> = query_rows(&e, &ref_sql)
                            .into_iter()
                            .map(|mut r| {
                                r.pop();
                                r
                            })
                            .collect();
                        (got, exp, plan)
                    }
                    Some(tx) => {
                        let plan = match execute_sql_in_txn(tx, &format!("EXPLAIN {sql}")).unwrap()
                        {
                            SqlResult::Explain(p) => p,
                            other => panic!("expected Explain, got {other:?}"),
                        };
                        let got = match execute_sql_in_txn(tx, &sql).unwrap() {
                            SqlResult::Query(rs) => rs.to_rows(),
                            other => panic!("expected Query, got {other:?}"),
                        };
                        let exp: Vec<Vec<Value>> = match execute_sql_in_txn(tx, &ref_sql).unwrap() {
                            SqlResult::Query(rs) => rs
                                .to_rows()
                                .into_iter()
                                .map(|mut r| {
                                    r.pop();
                                    r
                                })
                                .collect(),
                            other => panic!("expected Query, got {other:?}"),
                        };
                        (got, exp, plan)
                    }
                };
                assert!(
                    plan_text.contains(want_plan),
                    "[{storage}] {tag}: expected `{want_plan}` in EXPLAIN, got:\n{plan_text}"
                );
                assert_eq!(got, expected, "[{storage}] {tag}: result mismatch");
            };

        // 1. AVG decomposition (Int64 near i64::MAX, Decimal(10, 2) scale parity, Float64,
        //    all-NULL group, FILTER clause) with duplicate dim names (`GROUP BY c.name`).
        assert_preagg_matches_hash(
            None,
            "avg_reagg_types_and_filter",
            "c.name, COUNT(*), AVG(s.price_int), AVG(s.price_dec), AVG(s.weight_f64), \
             AVG(s.price_dec) FILTER (WHERE s.promo = true)",
            "FROM sales s JOIN cats c ON s.cat_id = c.id GROUP BY c.name",
            "ORDER BY c.name ASC",
            "PreAggJoin cats on=(id) reagg",
        );

        // 2. Filtered dimension (`c.active = true`): pre-scans dim + pushes surviving PKs into
        //    Stage 1 (`fold_keyed`) and re-aggregates AVG + SUM + COUNT.
        assert_preagg_matches_hash(
            None,
            "filtered_dim_selective",
            "c.name, COUNT(*), SUM(s.price_dec), AVG(s.price_dec)",
            "FROM sales s JOIN cats c ON s.cat_id = c.id WHERE c.active = true GROUP BY c.name",
            "ORDER BY c.name ASC",
            "PreAggJoin cats on=(id) reagg",
        );

        // 3. Filtered dimension matching ZERO rows: short-circuits cleanly without touching fact.
        assert_preagg_matches_hash(
            None,
            "filtered_dim_empty",
            "c.name, COUNT(*), AVG(s.price_dec)",
            "FROM sales s JOIN cats c ON s.cat_id = c.id WHERE c.name = 'NoSuchCategory' GROUP BY c.name",
            "ORDER BY c.name ASC",
            "PreAggJoin cats on=(id) reagg",
        );

        // 4. Two-dimension star join (`sales JOIN cats JOIN regions`) with non-PK GROUP BY
        //    re-aggregating across duplicate names in BOTH dimensions + AVG + dim filters!
        assert_preagg_matches_hash(
            None,
            "two_dim_star_reagg_filtered",
            "c.name, r.code, COUNT(*), SUM(s.price_dec), AVG(s.price_dec), AVG(s.weight_f64)",
            "FROM sales s \
             JOIN cats c ON s.cat_id = c.id \
             JOIN regions r ON s.region_id = r.id \
             WHERE c.active = true AND r.tier <= 2 \
             GROUP BY c.name, r.code",
            "ORDER BY c.name ASC, r.code ASC",
            "PreAggJoin cats,regions on=(id,id) reagg",
        );

        // 5. Two-dimension star join with BOTH PKs in GROUP BY (no Stage-2 re-aggregation).
        assert_preagg_matches_hash(
            None,
            "two_dim_star_pk_preserved",
            "c.id, c.name, r.id, r.code, COUNT(*), AVG(s.price_dec)",
            "FROM sales s \
             JOIN cats c ON s.cat_id = c.id \
             JOIN regions r ON s.region_id = r.id \
             GROUP BY c.id, c.name, r.id, r.code",
            "ORDER BY c.id ASC, r.id ASC",
            "PreAggJoin cats,regions on=(id,id)",
        );

        // 6. Uncommitted own writes across fact and both dims.
        let mut rw = e.begin();
        execute_sql_in_txn(&mut rw, "UPDATE cats SET active = true WHERE id = 2").unwrap();
        execute_sql_in_txn(
            &mut rw,
            "INSERT INTO sales VALUES (999, 2, 1, 2500, 25.00, 4.5, true)",
        )
        .unwrap();
        execute_sql_in_txn(&mut rw, "DELETE FROM regions WHERE id = 3").unwrap();
        assert_preagg_matches_hash(
            Some(&mut rw),
            "uncommitted_two_dim_star",
            "c.name, r.code, COUNT(*), AVG(s.price_dec), AVG(s.price_int)",
            "FROM sales s \
             JOIN cats c ON s.cat_id = c.id \
             JOIN regions r ON s.region_id = r.id \
             WHERE c.active = true \
             GROUP BY c.name, r.code",
            "ORDER BY c.name ASC, r.code ASC",
            "PreAggJoin cats,regions on=(id,id) reagg",
        );
        rw.abort();
    }
}

#[test]
fn pre_agg_join_vectorized_int_avg_no_cast_and_spill_parity() {
    use rizzdb_query::SqlResult;

    for storage in ["row", "column"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(9940 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE cats (
                    id BIGINT PRIMARY KEY,
                    name TEXT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE items (
                    id BIGINT PRIMARY KEY,
                    cat_id BIGINT NOT NULL,
                    p64 BIGINT NOT NULL,
                    p64_opt BIGINT,
                    p32 INT NOT NULL,
                    p16 SMALLINT NOT NULL,
                    flag BOOL NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "INSERT INTO cats VALUES (1, 'Alpha'), (2, 'Beta'), (3, 'Alpha'), (4, 'Gamma')",
        )
        .unwrap();

        let mut rows = Vec::new();
        for id in 1..=200_i64 {
            let cid = ((id - 1) % 4) + 1;
            // Push per-group sums well past i64::MAX on cat 1 and 3 (both map to 'Alpha')
            // to exercise widened i128->Decimal(38, 0) finalization across SparseGroups,
            // general Aggregator, fold_rows (FILTER), and fold_spilled.
            let p64 = if cid == 1 || cid == 3 {
                4_000_000_000_000_000_000_i64 + (id % 7)
            } else {
                1_000 + id * 13
            };
            let p64_opt = if cid == 4 || id % 5 == 0 {
                "NULL".to_owned()
            } else {
                p64.to_string()
            };
            let p32 = 100_000 + (id % 97);
            let p16 = 100 + (id % 53);
            let flag = id % 2 == 0;
            rows.push(format!(
                "({id}, {cid}, {p64}, {p64_opt}, {p32}, {p16}, {flag})"
            ));
        }
        execute_sql(&e, &format!("INSERT INTO items VALUES {}", rows.join(","))).unwrap();
        e.checkpoint_flushing().unwrap();

        let cases = [
            // 1. Non-NULL Int64 single-sum (hits Kernel + SparseGroups::One directly, zero CAST).
            (
                "sparse_one_non_null_i64",
                "c.name, COUNT(*), AVG(i.p64)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                None,
            ),
            // 2. Two Int64 AVGs (hits Kernel + SparseGroups::Two).
            (
                "sparse_two_non_null_i64",
                "c.name, AVG(i.p64), AVG(i.p64)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                None,
            ),
            // 3. Three Int64 AVGs (hits Kernel + SparseGroups::Many).
            (
                "sparse_many_non_null_i64",
                "c.name, AVG(i.p64), AVG(i.p64), AVG(i.p64)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                None,
            ),
            // 4. Mixed Int64 nullable (all-NULL group + mixed NULLs), Int32, Int16 (general Aggregator).
            (
                "general_aggregator_int_widths_and_nulls",
                "c.name, COUNT(*), AVG(i.p64), AVG(i.p64_opt), AVG(i.p32), AVG(i.p16)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                None,
            ),
            // 5. Filtered integer AVG near i64::MAX (hits AggState / fold_rows with widen_int).
            (
                "filtered_int_avg_fold_rows",
                "c.name, AVG(i.p64) FILTER (WHERE i.flag = true), AVG(i.p64_opt) FILTER (WHERE i.flag = true)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                None,
            ),
            // 6. Tight memory budget forcing Stage-1 spill with widened integer SUM.
            (
                "spilled_stage1_widened_int_sum",
                "c.name, COUNT(*), AVG(i.p64), AVG(i.p64_opt)",
                "FROM items i JOIN cats c ON i.cat_id = c.id GROUP BY c.name",
                "ORDER BY c.name ASC",
                Some(32 * 1024),
            ),
        ];

        for (tag, sel, body, ord, mem_limit) in cases {
            let sql = format!("SELECT {sel} {body} {ord}");
            let ref_sql = format!("SELECT {sel}, COUNT(DISTINCT i.id) {body} {ord}");
            let plan = match execute_sql(&e, &format!("EXPLAIN {sql}")).unwrap() {
                SqlResult::Explain(p) => p,
                other => panic!("expected Explain, got {other:?}"),
            };
            assert!(
                plan.contains("PreAggJoin cats on=(id) reagg"),
                "[{storage}] {tag}: expected PreAggJoin reagg, got:\n{plan}"
            );
            assert!(
                !plan.contains("CAST("),
                "[{storage}] {tag}: Stage-1 AVG sum must not emit per-row CAST, got:\n{plan}"
            );
            let got = match mem_limit {
                None => query_rows(&e, &sql),
                Some(bytes) => {
                    let pool = rizzdb_query::QueryMemoryPool::new(bytes);
                    super::under(pool.statement(), |st| {
                        let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(&e, &sql, st)?
                        else {
                            panic!("expected Query");
                        };
                        Ok(rs.to_rows())
                    })
                    .unwrap()
                }
            };
            let expected: Vec<Vec<Value>> = query_rows(&e, &ref_sql)
                .into_iter()
                .map(|mut r| {
                    r.pop();
                    r
                })
                .collect();
            assert_eq!(got, expected, "[{storage}] {tag}: result mismatch");
        }
    }
}
