use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

#[test]
fn json_path_operators_typed_extractors_cast_and_expr_group_by() {
    for storage in ["row", "column"] {
        let e = Engine::create(Arc::new(SimVfs::new(4601)), EngineConfig::default()).unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE TABLE products (
                    id BIGINT PRIMARY KEY,
                    category TEXT NOT NULL,
                    price BIGINT NOT NULL,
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
                Value::Int32(8),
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
        // Five rows: the index or the scan with the JSON test pushed down.
        assert!(
            plan.contains("OrderedIndex idx_cat")
                || plan.contains(
                    "TableColumnsScan products pushdown=category in ['laptop', 'laptop'] \
                     json_filters=[specs.processor:Text]"
                ),
            "{storage}: {plan}"
        );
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

/// The binder reads `json_col.key` (and `json_col.a.b`) as the key's text wherever a column may
/// appear, `ORDER BY` included; a table or alias of that name keeps its meaning.
#[test]
fn json_dot_paths_bind_in_every_clause() {
    let e = Engine::create(Arc::new(SimVfs::new(4613)), EngineConfig::default()).unwrap();
    execute_sql(&e, "CREATE TABLE jd (id BIGINT PRIMARY KEY, doc JSON)").unwrap();
    execute_sql(
        &e,
        r#"INSERT INTO jd VALUES (1, '{"k": "b", "n": {"m": "y"}}'), (2, '{"k": "a", "n": {"m": "z"}}')"#,
    )
    .unwrap();
    let ids = |sql: &str| -> Vec<Value> {
        query_rows(&e, sql)
            .into_iter()
            .map(|r| r[0].clone())
            .collect()
    };
    assert_eq!(
        ids("SELECT id FROM jd ORDER BY doc.k"),
        [Value::Int64(2), Value::Int64(1)]
    );
    assert_eq!(
        ids("SELECT id FROM jd ORDER BY doc.n.m DESC"),
        [Value::Int64(2), Value::Int64(1)]
    );
    assert_eq!(
        ids("SELECT id FROM jd WHERE doc.n.m = 'y'"),
        [Value::Int64(1)]
    );
    assert_eq!(
        query_rows(&e, "SELECT doc.k, jd.doc.k FROM jd WHERE id = 2"),
        vec![vec![Value::text("a"), Value::text("a")]]
    );
    // An alias named like the column is the alias.
    assert_eq!(
        ids("SELECT doc.id FROM jd AS doc ORDER BY doc.id"),
        [Value::Int64(1), Value::Int64(2)]
    );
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
                    id BIGINT PRIMARY KEY,
                    price BIGINT NOT NULL,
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
                && plan.contains("json_projs=[specs.processor:Text"),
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
            "CREATE TABLE catalog (id BIGINT PRIMARY KEY, name TEXT NOT NULL, specs JSON NOT NULL)",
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
            "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, specs JSON NOT NULL)",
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

    // Verify manifest-registered `.seg` file exists in VFS (no legacy `.jbm` sidecar) and fast
    // reopen loads cleanly with zero rebuilds.
    let files = vfs.list().unwrap();
    assert!(
        !files.iter().any(|name| name.ends_with(".jbm")),
        "JSON bitmap index must not write legacy .jbm files"
    );
    let jbm_seg_name = {
        let engine = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
        let report = engine.recovery_report().clone();
        assert!(
            report.derived_rebuilt.is_empty(),
            "clean reopen must not rebuild JSON bitmap index: {:?}",
            report.derived_rebuilt
        );
        let ro = engine.begin_read_only();
        let tid = ro.table("items").unwrap();
        let jbm_id = ro
            .indexes_of(tid)
            .into_iter()
            .find(|d| d.is_json_bitmap())
            .expect("json bitmap index")
            .id;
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
        let names = vfs.list().unwrap();
        let manifest = rizzdb_log::manifest::newest_valid_manifest(vfs.as_ref(), &names)
            .unwrap()
            .expect("manifest after close");
        let seg_entry = manifest
            .index_segments
            .get(&jbm_id)
            .expect("manifest index_segments entry for json bitmap");
        let seg_file = seg_entry
            .base
            .or_else(|| seg_entry.deltas.first().copied())
            .expect("at least one .seg file for json bitmap")
            .file;
        rizzdb_log::files::file_name(seg_file.id, rizzdb_log::files::FileKind::IndexSegment)
    };

    // Corrupt the manifest-registered `.seg` file -> P3 resilience detects corruption, logs it in
    // `derived_rebuilt`, rebuilds only that index from the authoritative table, and succeeds.
    vfs.remove(&jbm_seg_name).unwrap();
    {
        let mut f = vfs.create(&jbm_seg_name).unwrap();
        f.append(b"corrupted-json-bitmap-bytes").unwrap();
        f.sync().unwrap();
    }
    {
        let engine = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();
        let report = engine.recovery_report().clone();
        assert!(
            report
                .derived_rebuilt
                .iter()
                .any(|(_, reason)| reason.starts_with("json segment load failed: ")),
            "corrupted .seg must trigger P3 rebuild: {:?}",
            report.derived_rebuilt
        );
        let ro = engine.begin_read_only();
        let tid = ro.table("items").unwrap();
        let jbm_id = ro
            .indexes_of(tid)
            .into_iter()
            .find(|d| d.is_json_bitmap())
            .expect("json bitmap index")
            .id;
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

        let rebuilt_seg_files: Vec<String> = engine
            .current_manifest()
            .index_segments
            .get(&jbm_id)
            .map(|e| {
                e.segments()
                    .map(|s| {
                        rizzdb_log::files::file_name(
                            s.file.id,
                            rizzdb_log::files::FileKind::IndexSegment,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(!rebuilt_seg_files.is_empty());

        // Drop the JSON bitmap index -> Scan path still answers identically, and the next
        // checkpoint retires the manifest-registered `.seg` files.
        execute_sql(&engine, "DROP INDEX idx_items_specs").unwrap();
        let ro2 = engine.begin_read_only();
        let (fc2, path2) = facets(&ro2, &fq).unwrap();
        assert_eq!(path2, FacetPath::Scan);
        assert_eq!(fc2.matched, 2);
        assert_eq!(fc2.json_columns, fc.json_columns);
        drop(ro2);
        engine.checkpoint().unwrap();
        for name in &rebuilt_seg_files {
            assert!(
                !vfs.exists(name).unwrap(),
                "checkpoint after DROP INDEX must retire .seg file {name}"
            );
        }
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
                    id BIGINT PRIMARY KEY,
                    category_id BIGINT NOT NULL,
                    brand TEXT NOT NULL,
                    in_stock BOOL NOT NULL,
                    price_cents BIGINT NOT NULL,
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
        "CREATE TABLE gear (id BIGINT PRIMARY KEY, price BIGINT NOT NULL, specs JSON NOT NULL)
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

    // 2. JSON-path COUNT(*) GROUP BY -> planner pushes down to JsonBitmapFacetAggregate.
    let (agg_rs, agg_stats) = rizzdb_query::execute_sql_query_with_stats(
        &ro,
        "SELECT specs->>'processor', COUNT(*) FROM gear GROUP BY specs->>'processor' ORDER BY 1 ASC",
    )
    .unwrap();
    assert!(
        agg_stats.plan.contains("JsonBitmapFacetAggregate gear"),
        "expected JsonBitmapFacetAggregate, got: {}",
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

    // 3. Wide analytical GROUP BY with SUM(id) -> planner stays on TableColumnsScan (shredded).
    let (sum_rs, sum_stats) = rizzdb_query::execute_sql_query_with_stats(
        &ro,
        "SELECT specs->>'processor', SUM(id) FROM gear GROUP BY specs->>'processor' ORDER BY 1 ASC",
    )
    .unwrap();
    assert!(
        sum_stats.plan.contains("TableColumnsScan gear"),
        "expected TableColumnsScan, got: {}",
        sum_stats.plan
    );
    assert_eq!(sum_rs.to_rows().len(), agg_rs.to_rows().len());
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
                    id BIGINT PRIMARY KEY,
                    cat BIGINT NOT NULL,
                    brand TEXT NOT NULL,
                    price BIGINT NOT NULL,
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
            stats_empty.plan.contains("candidates=0")
                || stats_empty.plan.contains("Empty catalog_items"),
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
                    id BIGINT PRIMARY KEY,
                    cat BIGINT NOT NULL,
                    in_stock BOOL NOT NULL,
                    rating BIGINT NOT NULL,
                    price BIGINT NOT NULL
                ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let n = 3_000i64;
        let tid = engine.begin_read_only().table("listings").unwrap();
        let mut tx = engine.begin();
        for i in 1..=n {
            let cat = i % 5;
            let in_stock = i % 10 != 0;
            let rating = 30 + (i % 21); // 30..=50
            let price = 100 + ((i * 37) % 5000);
            tx.insert(
                tid,
                rizzdb_core::Row::new(vec![
                    Value::Int64(i),
                    Value::Int64(cat),
                    Value::Bool(in_stock),
                    Value::Int64(rating),
                    Value::Int64(price),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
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
        engine.checkpoint_flushing().unwrap();
        // The PK-walk bounds below follow from the row tree's row estimate: settle the
        // background maintenance first, so a compaction in flight cannot change it mid-test.
        assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());

        let ro = engine.begin_read_only();
        assert_eq!(
            ro.table_rows_estimate(tid),
            Some(n as u64),
            "[{storage}] the settled row estimate the PK-walk bounds rely on"
        );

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

/// Cross-representation parity test (row-primary, column-primary memtable, column-primary flushed
/// and compacted, and JSON-bitmap indexed and reopened) covering `u64 > i64::MAX`, nested parent
/// object paths (`$.gpu`), float-to-text formatting (`10.0` vs `10`), `-0.0`, JSON arrays, and
/// deep (`> 8`) paths (`ADR-0049`).
#[test]
fn json_shredded_and_bitmap_parity_u64_nested_float_text_and_overflow() {
    let deep_json = r#"{"a":{"b":{"c":{"d":{"e":{"f":{"g":{"h":{"i":"deep"}}}}}}}}}"#;
    let inserts = [
        // 1: pure nested object (100% shredded when flushed: residual == None on uniform chunk)
        (
            1,
            r#"{"brand":"Kinetix","gpu":{"brand":"NVIDIA","vram":24},"price":10.0}"#,
        ),
        (
            2,
            r#"{"brand":"Solstice","gpu":{"brand":"AMD","vram":16},"price":10.0}"#,
        ),
        // 3: integer price `10` (must format as "10", NOT "10.0")
        (
            3,
            r#"{"brand":"Kinetix","gpu":{"brand":"NVIDIA","vram":12},"price":10}"#,
        ),
        // 4: u64 > i64::MAX (must NOT be corrupted into 1e19 on column-primary shredding)
        (4, r#"{"big":10000000000000000001,"brand":"BigInt"}"#),
        // 5: negative zero `-0.0` and JSON array
        (5, r#"{"brand":"Edge","neg":-0.0,"tags":["oled","pro"]}"#),
        // 6: path deeper than MAX_JSON_FLATTEN_DEPTH (8)
        (6, deep_json),
    ];

    let queries = [
        "SELECT id, doc FROM items ORDER BY id ASC",
        "SELECT id, JSON_TEXT(doc, '$.big') FROM items WHERE JSON_TEXT(doc, '$.big') = '10000000000000000001' ORDER BY id ASC",
        "SELECT id, JSON_EXTRACT(doc, '$.gpu') FROM items ORDER BY id ASC",
        "SELECT id, JSON_TEXT(doc, '$.gpu') FROM items WHERE JSON_TEXT(doc, '$.gpu') = '{\"brand\":\"NVIDIA\",\"vram\":24}' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_EXTRACT(doc, '$.gpu') IS NOT NULL ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_EXTRACT(doc, '$.brand') IS NOT NULL ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.gpu.brand') = 'NVIDIA' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.price') = '10.0' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.price') = '10' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_FLOAT(doc, '$.neg') = 0.0 ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.neg') = '-0.0' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.tags') = '[\"oled\",\"pro\"]' ORDER BY id ASC",
        "SELECT id FROM items WHERE JSON_TEXT(doc, '$.a.b.c.d.e.f.g.h.i') = 'deep' ORDER BY id ASC",
    ];

    let run_all =
        |e: &Engine| -> Vec<Vec<Vec<Value>>> { queries.iter().map(|q| query_rows(e, q)).collect() };

    // 1. Reference baseline: Row-primary LSM table.
    let row_engine = Engine::create(
        Arc::new(SimVfs::new(801)),
        EngineConfig {
            row_storage: rizzdb_txn::RowStorage::Lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    execute_sql(
        &row_engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, doc JSON)",
    )
    .unwrap();
    for (id, j) in inserts {
        execute_sql(
            &row_engine,
            &format!("INSERT INTO items VALUES ({id}, JSON '{j}')"),
        )
        .unwrap();
    }
    let baseline = run_all(&row_engine);

    // Sanity-check key expectations on baseline itself so we cannot pass via mutual wrongness.
    assert_eq!(
        baseline[1],
        vec![vec![Value::Int64(4), Value::text("10000000000000000001")]],
        "u64 > i64::MAX must stay exact"
    );
    assert_eq!(
        baseline[3],
        vec![vec![
            Value::Int64(1),
            Value::text(r#"{"brand":"NVIDIA","vram":24}"#)
        ]],
        "nested parent path $.gpu must match"
    );
    assert_eq!(
        baseline[7],
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]],
        "float 10.0 must match '10.0'"
    );
    assert_eq!(
        baseline[8],
        vec![vec![Value::Int64(3)]],
        "int 10 must match '10' only"
    );
    assert_eq!(
        baseline[9],
        vec![vec![Value::Int64(5)]],
        "-0.0 float == 0.0"
    );
    assert_eq!(
        baseline[10],
        vec![vec![Value::Int64(5)]],
        "-0.0 text == '-0.0'"
    );
    assert_eq!(
        baseline[11],
        vec![vec![Value::Int64(5)]],
        "array text match"
    );
    assert_eq!(
        baseline[12],
        vec![vec![Value::Int64(6)]],
        "depth > 8 path match"
    );

    // 2. Column-primary: memtable, flushed (separate pure-nested chunk + edge-case chunk so the
    //    pure-nested chunk has `residual == None`), compacted, JSON-bitmap indexed, and reopened!
    let col_vfs = SimVfs::new(802);
    let col_cfg = EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Column,
        ..EngineConfig::default()
    };
    let col_engine = Engine::create(Arc::new(col_vfs.clone()), col_cfg.clone()).unwrap();
    execute_sql(
        &col_engine,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, doc JSON)",
    )
    .unwrap();
    // Flush rows 1..=2 first into a 100%-shredded (`residual == None`) chunk with nested `gpu.*`
    // and float `10.0`.
    for (id, j) in &inserts[..2] {
        execute_sql(
            &col_engine,
            &format!("INSERT INTO items VALUES ({id}, JSON '{j}')"),
        )
        .unwrap();
    }
    col_engine.checkpoint_flushing().unwrap();
    // Insert rows 3..=6 into memtable -> test mixed flushed + memtable state.
    for (id, j) in &inserts[2..] {
        execute_sql(
            &col_engine,
            &format!("INSERT INTO items VALUES ({id}, JSON '{j}')"),
        )
        .unwrap();
    }
    assert_eq!(
        run_all(&col_engine),
        baseline,
        "column-primary mixed flushed + memtable must match baseline"
    );

    // Flush remaining rows and compact all runs together.
    col_engine.checkpoint_flushing().unwrap();
    assert_eq!(
        run_all(&col_engine),
        baseline,
        "column-primary fully flushed must match baseline"
    );

    // Build JSON bitmap index over flushed shredded chunks and verify parity.
    execute_sql(
        &col_engine,
        "CREATE INDEX idx_items_doc ON items USING BITMAP (doc)",
    )
    .unwrap();
    assert_eq!(
        run_all(&col_engine),
        baseline,
        "column-primary + JsonBitmap (built from shredded runs) must match baseline"
    );

    // Persist index and reopen from disk, then verify parity again.
    col_engine.checkpoint_flushing().unwrap();
    drop(col_engine);
    let reopened = Engine::open(Arc::new(col_vfs), col_cfg).unwrap();
    assert_eq!(
        run_all(&reopened),
        baseline,
        "column-primary + persisted JsonBitmap after reopen must match baseline"
    );

    // Also test a pure-nested table (residual == None across the entire table) for `$.gpu`
    // both before and after creating a JSON bitmap index.
    execute_sql(
        &reopened,
        "CREATE TABLE pure_nested (id BIGINT PRIMARY KEY, doc JSON)",
    )
    .unwrap();
    execute_sql(
        &reopened,
        r#"INSERT INTO pure_nested VALUES
            (1, JSON '{"gpu":{"brand":"NVIDIA","vram":24}}'),
            (2, JSON '{"gpu":{"brand":"AMD","vram":16}}')"#,
    )
    .unwrap();
    reopened.checkpoint_flushing().unwrap();
    let expected_gpu = vec![vec![
        Value::Int64(1),
        Value::text(r#"{"brand":"NVIDIA","vram":24}"#),
    ]];
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT id, JSON_TEXT(doc, '$.gpu') FROM pure_nested WHERE JSON_TEXT(doc, '$.gpu') = '{"brand":"NVIDIA","vram":24}'"#
        ),
        expected_gpu,
        "pure-nested shredded chunk with residual=None must reconstruct $.gpu"
    );
    execute_sql(
        &reopened,
        "CREATE INDEX idx_pure_nested ON pure_nested USING BITMAP (doc)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT id, JSON_TEXT(doc, '$.gpu') FROM pure_nested WHERE JSON_TEXT(doc, '$.gpu') = '{"brand":"NVIDIA","vram":24}'"#
        ),
        expected_gpu,
        "pure-nested JsonBitmap built from shredded runs must reconstruct $.gpu"
    );
}

#[test]
fn sql_ordered_index_plus_json_bitmap_top_n_parity() {
    use rizzdb_query::{execute_sql_in_txn, execute_sql_query_with_stats};

    for with_scalar_bitmap in [true, false] {
        let vfs = Arc::new(SimVfs::new(9810 + u64::from(with_scalar_bitmap)));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE products (
                id BIGINT PRIMARY KEY,
                category_id BIGINT NOT NULL,
                name TEXT NOT NULL,
                price_cents BIGINT NOT NULL,
                specs JSON NOT NULL
            ) WITH (storage = 'column')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_prod_cat_price ON products (category_id, price_cents, id)",
        )
        .unwrap();
        if with_scalar_bitmap {
            execute_sql(
                &engine,
                "CREATE INDEX idx_prod_cat_bm ON products USING BITMAP (category_id)",
            )
            .unwrap();
        }
        execute_sql(
            &engine,
            "CREATE INDEX idx_prod_specs ON products USING BITMAP (specs)",
        )
        .unwrap();

        let displays = ["oled", "ips", "mini-led", "oled"]; // 50% broad selectivity on 'oled'!
        let mut vals = Vec::with_capacity(400);
        for i in 1..=400i64 {
            let id = if i % 2 == 0 { 1000 - i } else { i };
            let cat = i % 4;
            let price = ((i * 73) % 120) * 100 + 99;
            let disp = displays[((i / 4) as usize) % displays.len()];
            vals.push(format!(
                r#"({id}, {cat}, 'Item {id}', {price}, JSON '{{"display":"{disp}","gen":{}}}')"#,
                i % 5
            ));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO products VALUES {}", vals.join(", ")),
        )
        .unwrap();

        let run_parity = |eng: &Engine, stage: &str| {
            let ro = eng.begin_read_only();
            let cases = [
                (
                    "SELECT id, name, price_cents FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'oled' \
                     ORDER BY price_cents ASC, id ASC LIMIT 20",
                    "idx_prod_cat_price",
                ),
                (
                    "SELECT id, name, price_cents FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'oled' \
                     ORDER BY price_cents ASC, id ASC LIMIT 12 OFFSET 5",
                    "idx_prod_cat_price",
                ),
                (
                    "SELECT id, name, price_cents, specs->>'display' FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'oled' \
                     ORDER BY price_cents DESC, id DESC LIMIT 15",
                    "idx_prod_cat_price",
                ),
                (
                    "SELECT id, price_cents FROM products \
                     WHERE specs->>'display' = 'oled' \
                     ORDER BY id ASC LIMIT 3 OFFSET 1",
                    "PRIMARY",
                ),
                (
                    "SELECT id, price_cents FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'crt' \
                     ORDER BY price_cents ASC, id ASC LIMIT 10",
                    "empty",
                ),
                (
                    "SELECT id, price_cents FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'oled' \
                     ORDER BY price_cents ASC, id ASC LIMIT 20",
                    "idx_prod_cat_price",
                ),
                (
                    "SELECT id, price_cents FROM products \
                     WHERE category_id = 1 AND specs->>'display' = 'oled' \
                     ORDER BY price_cents ASC, id ASC LIMIT 0",
                    "empty",
                ),
            ];
            for (sql, expected_idx) in cases {
                let (fast_rs, stats) = execute_sql_query_with_stats(&ro, sql).unwrap();
                // The read in order takes only the rows the JSON-path bitmap index keeps.
                let read = match expected_idx {
                    "empty" => "Empty products".to_owned(),
                    "PRIMARY" => "RowRangeScan products".to_owned(),
                    idx => format!("OrderedIndex {idx}"),
                };
                assert!(
                    stats.plan.contains("Empty products")
                        || stats.plan.contains("stop=first(0)")
                        || stats.plan.contains(&read) && stats.plan.contains("JsonBitmap"),
                    "[{stage}, bm={with_scalar_bitmap}] expected {read} over the JSON bitmap, got: {}",
                    stats.plan
                );
                // Force full scan by adding a non-pushable residual predicate `id + 0 = id`.
                let ref_sql = sql.replacen("WHERE ", "WHERE id + 0 = id AND ", 1);
                let (ref_rs, _) = execute_sql_query_with_stats(&ro, &ref_sql).unwrap();
                assert_eq!(
                    fast_rs.to_rows(),
                    ref_rs.to_rows(),
                    "[{stage}, bm={with_scalar_bitmap}] parity mismatch for {sql}"
                );
            }
            // Non-key ORDER BY column (Json) must still fail validation even with LIMIT 0.
            let non_key_err = execute_sql_query_with_stats(
                &ro,
                "SELECT id FROM products WHERE specs->>'display' = 'oled' ORDER BY specs ASC LIMIT 0",
            );
            assert!(
                non_key_err.is_err(),
                "[{stage}, bm={with_scalar_bitmap}] ORDER BY Json LIMIT 0 must return an error"
            );
        };

        run_parity(&engine, "in-memory");

        // Uncommitted write inside an open transaction must stay MVCC-exact (fallback cleanly).
        let mut tx = engine.begin();
        execute_sql_in_txn(
            &mut tx,
            r#"INSERT INTO products VALUES (-10, 1, 'Cheapest OLED', 1, JSON '{"display":"oled","gen":9}')"#,
        )
        .unwrap();
        let (tx_rs, _) = execute_sql_query_with_stats(
            &tx,
            "SELECT id, price_cents FROM products \
             WHERE category_id = 1 AND specs->>'display' = 'oled' \
             ORDER BY price_cents ASC, id ASC LIMIT 5",
        )
        .unwrap();
        let tx_rows = tx_rs.to_rows();
        assert_eq!(tx_rows[0], vec![Value::Int64(-10), Value::Int64(1)]);
        tx.commit().unwrap();

        engine.checkpoint_flushing().unwrap();
        run_parity(&engine, "post-checkpoint");
        drop(engine);

        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        run_parity(&reopened, "reopened");
    }
}

#[test]
fn sql_parent_fk_non_fk_column_update_patch_and_indexes() {
    let vfs = Arc::new(SimVfs::new(9820));
    let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            sku TEXT NOT NULL UNIQUE,
            category_id BIGINT NOT NULL,
            brand TEXT NOT NULL,
            name TEXT NOT NULL,
            price_cents BIGINT NOT NULL,
            stock BIGINT NOT NULL,
            specs JSON NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE orders (
            id BIGINT PRIMARY KEY,
            total_cents BIGINT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE order_items (
            id BIGINT PRIMARY KEY,
            order_id BIGINT NOT NULL REFERENCES orders(id),
            product_id BIGINT NOT NULL REFERENCES products(id),
            product_sku TEXT NOT NULL REFERENCES products(sku),
            qty BIGINT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_p_cat_price ON products (category_id, price_cents, id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_p_bm ON products USING BITMAP (category_id, brand)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_p_specs ON products USING BITMAP (specs)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_p_fts ON products USING FULLTEXT (name, brand, specs)",
    )
    .unwrap();

    execute_sql(
        &engine,
        r#"INSERT INTO products VALUES
            (1, 'SKU-1', 1, 'NordTech', 'Pro Ultrabook', 1000, 10, JSON '{"display":"oled"}'),
            (2, 'SKU-2', 1, 'Aether', 'Studio Laptop', 1500, 10, JSON '{"display":"ips"}')"#,
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO orders VALUES (100, 1000)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO order_items VALUES (1, 100, 1, 'SKU-1', 1)",
    )
    .unwrap();

    // Updating non-FK columns (`stock`, `price_cents`) on a parent table referenced by child FK
    // uses `WriteOp::Patch` (skipping FTS + JsonBitmap) and preserves all secondary indexes.
    execute_sql(
        &engine,
        "UPDATE products SET stock = stock - 1 WHERE id = 1 AND stock >= 1",
    )
    .unwrap();
    execute_sql(
        &engine,
        "UPDATE products SET price_cents = 2000 WHERE id = 1",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT stock, price_cents FROM products WHERE id = 1"
        ),
        vec![vec![Value::Int64(9), Value::Int64(2000)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE category_id = 1 AND specs->>'display' = 'oled' ORDER BY price_cents ASC, id ASC LIMIT 5"
        ),
        vec![vec![Value::Int64(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 5"
        ),
        vec![vec![Value::Int64(1)]]
    );
    // Ordered index reflects updated `price_cents = 2000` (product 2 at 1500 now precedes product 1).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE category_id = 1 ORDER BY price_cents ASC, id ASC"
        ),
        vec![vec![Value::Int64(2)], vec![Value::Int64(1)]]
    );

    // Patching the JSON `specs` column itself MUST still update both JsonBitmap and FTS!
    execute_sql(
        &engine,
        r#"UPDATE products SET specs = JSON '{"display":"mini-led"}' WHERE id = 1"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE specs->>'display' = 'oled'"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM products WHERE specs->>'display' = 'mini-led'"
        ),
        vec![vec![Value::Int64(1)]]
    );

    // Updating the referenced UNIQUE parent column `sku` MUST still enforce the FK constraint!
    let err = execute_sql(&engine, "UPDATE products SET sku = 'SKU-99' WHERE id = 1").unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::ForeignKeyViolation { .. }),
        "expected ForeignKeyViolation when modifying referenced parent UNIQUE column, got: {err:?}"
    );
    // Updating the PK column `id` MUST still be rejected!
    let pk_err = execute_sql(&engine, "UPDATE products SET id = 99 WHERE id = 1").unwrap_err();
    assert!(
        matches!(pk_err, rizzdb_core::Error::PrimaryKeyChanged { .. }),
        "expected PrimaryKeyChanged when modifying PK, got: {pk_err:?}"
    );

    // Updating a child FK column (`order_items.product_id`) to a non-existent product MUST fail!
    let child_err = execute_sql(
        &engine,
        "UPDATE order_items SET product_id = 999 WHERE id = 1",
    )
    .unwrap_err();
    assert!(
        matches!(child_err, rizzdb_core::Error::ForeignKeyViolation { .. }),
        "expected ForeignKeyViolation when modifying child FK column, got: {child_err:?}"
    );
    // Updating a non-FK column on child (`qty`) succeeds via Patch.
    execute_sql(&engine, "UPDATE order_items SET qty = 3 WHERE id = 1").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT qty FROM order_items WHERE id = 1"),
        vec![vec![Value::Int64(3)]]
    );
}

#[test]
fn unified_bitmap_and_json_bitmap_aggregate_and_count_parity() {
    for storage in ["column", "row"] {
        let e = Engine::create(
            Arc::new(SimVfs::new(4670 + u64::from(storage == "row"))),
            EngineConfig::default(),
        )
        .unwrap();
        for tbl in ["items", "items_plain"] {
            execute_sql(
                &e,
                &format!(
                    "CREATE TABLE {tbl} (
                        id BIGINT PRIMARY KEY,
                        grp BIGINT NOT NULL,
                        stock BIGINT NOT NULL,
                        amount BIGINT,
                        active BOOLEAN NOT NULL,
                        attrs JSON
                    ) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
        }
        // Only `items` gets bitmap, banded bitmap, JSON bitmap, and ordered indexes.
        execute_sql(&e, "CREATE INDEX idx_items_grp ON items USING BITMAP (grp)").unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_items_active ON items USING BITMAP (active)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_items_stock ON items USING BITMAP (stock BANDS (1, 10, 20, 50, 100))",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_items_amount ON items USING ORDERED (amount, id)",
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_items_attrs ON items USING BITMAP (attrs)",
        )
        .unwrap();
        wait_ordered_indexes_ready(&e, "items");

        let mut rows_sql = Vec::new();
        for i in 1_i64..=320 {
            let grp = (i % 5) + 1;
            let stock = (i * 7) % 120;
            let amount = if i % 17 == 0 {
                "NULL".to_owned()
            } else {
                format!("{}", (i * 131) % 10_000)
            };
            let active = if i % 3 == 0 { "false" } else { "true" };
            let attrs = match i % 10 {
                0 => "NULL".to_owned(),
                1 => r#"JSON '{"cpu":"M3","ram":16,"touch":true,"score":1.5}'"#.to_owned(),
                2 => r#"JSON '{"cpu":"M3","ram":32,"touch":false,"score":2.0}'"#.to_owned(),
                3 => r#"JSON '{"cpu":"i7","ram":16,"touch":true,"tags":[1,2]}'"#.to_owned(),
                4 => r#"JSON '{"cpu":"i7","ram":"32","touch":"yes"}'"#.to_owned(),
                5 => r#"JSON '{"cpu":null,"ram":64,"touch":false}'"#.to_owned(),
                6 => r#"JSON '{"ram":16}'"#.to_owned(),
                7 => r#"JSON '{"cpu":["arr"],"ram":8,"touch":true}'"#.to_owned(),
                8 => r#"JSON '{"cpu":{"nested":1},"ram":16,"touch":false}'"#.to_owned(),
                _ => r#"JSON '{"cpu":"Ryzen","ram":32,"touch":true,"score":3.25}'"#.to_owned(),
            };
            rows_sql.push(format!(
                "({i}, {grp}, {stock}, {amount}, {active}, {attrs})"
            ));
        }
        let values = rows_sql.join(",");
        for tbl in ["items", "items_plain"] {
            execute_sql(&e, &format!("INSERT INTO {tbl} VALUES {values}")).unwrap();
        }
        e.checkpoint_flushing().unwrap();

        let queries: &[(&str, Option<&str>)] = &[
            ("SELECT COUNT(*) FROM {t}", Some("BitmapLiveCount")),
            ("SELECT COUNT(*) FROM {t} WHERE grp = 1", Some("BitmapScan")),
            (
                "SELECT COUNT(*) FROM {t} WHERE grp = 1 AND active = true",
                Some("BitmapScan"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock <= 20",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock < 20",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock >= 10 AND stock <= 50 AND grp = 2",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock < 1",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock > 500",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE stock > 50 AND stock < 10",
                Some("Empty"),
            ),
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE grp = 1",
                Some("IndexExtremes"),
            ),
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE grp = 1 AND active = true",
                Some("IndexExtremes"),
            ),
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE grp = 999",
                Some("IndexExtremes"),
            ),
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE grp = 1 AND attrs->>'cpu' = 'M3'",
                Some("IndexExtremes"),
            ),
            (
                "SELECT grp, COUNT(*) FROM {t} GROUP BY grp ORDER BY grp ASC NULLS LAST",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT grp, COUNT(*) FROM {t} WHERE active = true GROUP BY grp ORDER BY grp ASC NULLS LAST",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT active, COUNT(*) FROM {t} WHERE grp = 1 GROUP BY active ORDER BY active ASC",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE grp = 1 GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            (
                "SELECT JSON_INT(attrs, 'ram'), COUNT(*) FROM {t} WHERE grp = 2 GROUP BY JSON_INT(attrs, 'ram') ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            (
                "SELECT JSON_BOOL(attrs, 'touch'), COUNT(*) FROM {t} WHERE active = true GROUP BY JSON_BOOL(attrs, 'touch') ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE grp = 1 AND JSON_BOOL(attrs, 'touch') = true GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            // Float path as text falls back cleanly to HashAggregate to avoid formatting drift.
            (
                "SELECT attrs->>'score', COUNT(*) FROM {t} GROUP BY attrs->>'score' ORDER BY 1 ASC NULLS LAST",
                None,
            ),
            // Discrete unbanded bitmap range predicates (`>=`, `<=`, empty range).
            (
                "SELECT COUNT(*) FROM {t} WHERE grp >= 2",
                Some("BitmapScan"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE grp >= 2 AND grp <= 3",
                Some("BitmapScan"),
            ),
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE grp >= 2",
                Some("IndexExtremes"),
            ),
            (
                "SELECT active, COUNT(*) FROM {t} WHERE grp >= 2 GROUP BY active ORDER BY active ASC",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE grp >= 2 GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            // Banded bitmap range predicates composed with extremes, scalar facets, and JSON facets.
            (
                "SELECT MIN(amount), MAX(amount) FROM {t} WHERE stock >= 10 AND stock <= 50",
                Some("IndexExtremes"),
            ),
            (
                "SELECT grp, COUNT(*) FROM {t} WHERE stock >= 10 AND stock <= 50 GROUP BY grp ORDER BY grp ASC NULLS LAST",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT attrs->>'cpu', COUNT(*) FROM {t} WHERE grp = 1 AND stock >= 10 AND stock <= 50 GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
                Some("JsonBitmapFacetAggregate"),
            ),
            // Conditional-count bitmap pushdown (SUM(CASE ...), COUNT(*) FILTER, COUNT(CASE ...),
            // multi-column histograms, non-empty 0-match ELSE 0 vs ELSE NULL, and empty input).
            (
                "SELECT SUM(CASE WHEN grp >= 2 THEN 1 ELSE 0 END), SUM(CASE WHEN grp >= 3 THEN 1 ELSE 0 END), SUM(CASE WHEN grp >= 99 THEN 1 ELSE 0 END), SUM(CASE WHEN grp >= 99 THEN 1 END) FROM {t}",
                Some("BitmapConditionalAggregate"),
            ),
            (
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE active = true), COUNT(CASE WHEN grp = 1 THEN 1 END) FROM {t} WHERE stock >= 10 AND stock <= 50",
                Some("BitmapConditionalAggregate"),
            ),
            (
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE active = true), SUM(CASE WHEN grp >= 2 THEN 1 ELSE 0 END), SUM(CASE WHEN grp >= 2 THEN 1 END) FROM {t} WHERE grp = 999",
                Some("BitmapConditionalAggregate"),
            ),
        ];

        // 1. Committed snapshot parity + EXPLAIN verification.
        let ro = e.begin();
        for (tpl, expected_plan) in queries {
            let q_idx = tpl.replace("{t}", "items");
            let q_plain = tpl.replace("{t}", "items_plain");
            let (rs_idx, stats_idx) = rizzdb_query::execute_sql_query_with_stats(&ro, &q_idx)
                .unwrap_or_else(|err| panic!("failed {q_idx}: {err}"));
            let rs_plain = rizzdb_query::execute_sql_query_with_stats(&ro, &q_plain)
                .unwrap()
                .0;
            assert_eq!(
                rs_idx.to_rows(),
                rs_plain.to_rows(),
                "storage={storage} committed mismatch on: {q_idx}"
            );
            if let Some(want) = expected_plan {
                let plan_text = match execute_sql(&e, &format!("EXPLAIN {q_idx}")).unwrap() {
                    SqlResult::Explain(p) => p,
                    other => panic!("expected Explain for `{q_idx}`, got {other:?}"),
                };
                assert!(
                    plan_text.contains(want) || stats_idx.plan.contains(want),
                    "storage={storage} expected {want} in EXPLAIN for `{q_idx}`, got:\n{plan_text}\nstats.plan={}",
                    stats_idx.plan
                );
            }
        }

        // 2. Uncommitted own-write overlay parity (INSERT, UPDATE, DELETE inside one txn) AND
        //    older MVCC snapshot isolation (`ro` still sees pre-commit values after `rw` commits).
        let mut rw = e.begin();
        for tbl in ["items", "items_plain"] {
            execute_sql_in_txn(
                &mut rw,
                &format!(
                    "INSERT INTO {tbl} VALUES
                        (901, 1, 5, 1, true, JSON '{{\"cpu\":\"M4\",\"ram\":128,\"touch\":true}}'),
                        (902, 2, 20, 99999, false, JSON '{{\"cpu\":\"M3\",\"ram\":16,\"touch\":false}}')"
                ),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!(
                    "UPDATE {tbl} SET grp = 1, amount = 50000, attrs = JSON '{{\"cpu\":\"M4\",\"ram\":64,\"touch\":true}}' WHERE id = 2"
                ),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!("DELETE FROM {tbl} WHERE id IN (1, 11, 17)"),
            )
            .unwrap();
        }
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "items");
            let q_plain = tpl.replace("{t}", "items_plain");
            let a = match execute_sql_in_txn(&mut rw, &q_idx).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected query result, got {other:?}"),
            };
            let b = match execute_sql_in_txn(&mut rw, &q_plain).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected query result, got {other:?}"),
            };
            assert_eq!(
                a, b,
                "storage={storage} uncommitted overlay mismatch on: {q_idx}"
            );
        }
        rw.commit().unwrap();

        // Older snapshot `ro` MUST remain isolated from `rw`'s committed mutations.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "items");
            let q_plain = tpl.replace("{t}", "items_plain");
            let a = rizzdb_query::execute_sql_query_with_stats(&ro, &q_idx)
                .unwrap()
                .0
                .to_rows();
            let b = rizzdb_query::execute_sql_query_with_stats(&ro, &q_plain)
                .unwrap()
                .0
                .to_rows();
            assert_eq!(
                a, b,
                "storage={storage} older snapshot mismatch on: {q_idx}"
            );
        }
        drop(ro);

        // Fresh snapshot sees post-commit state identically on indexed and plain tables.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "items");
            let q_plain = tpl.replace("{t}", "items_plain");
            assert_eq!(
                query_rows(&e, &q_idx),
                query_rows(&e, &q_plain),
                "storage={storage} post-commit mismatch on: {q_idx}"
            );
        }
    }
}

#[test]
fn hierarchical_bitmap_level_tree_high_card_and_banded_range_facets_parity() {
    use rizzdb_query::{SqlResult, execute_sql_in_txn};

    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(7780 + u64::from(storage == "row")));
        let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        let band_bounds: String = (1..=32)
            .map(|b| (b * 100).to_string())
            .collect::<Vec<_>>()
            .join(", ");

        for tbl in ["cat_idx", "cat_plain"] {
            execute_sql(
                &e,
                &format!(
                    "CREATE TABLE {tbl} (
                        id BIGINT PRIMARY KEY,
                        price_exact BIGINT NOT NULL,
                        price_banded BIGINT NOT NULL,
                        brand TEXT NOT NULL,
                        in_stock BOOL NOT NULL
                    ) WITH (storage = '{storage}')"
                ),
            )
            .unwrap();
        }
        // High-cardinality unbanded bitmap index (> 256 distinct values!) + 32-band banded index
        // + facet columns.
        execute_sql(
            &e,
            "CREATE INDEX idx_cat_exact ON cat_idx USING BITMAP (price_exact)",
        )
        .unwrap();
        execute_sql(
            &e,
            &format!(
                "CREATE INDEX idx_cat_banded ON cat_idx USING BITMAP (price_banded BANDS ({band_bounds}))"
            ),
        )
        .unwrap();
        execute_sql(
            &e,
            "CREATE INDEX idx_cat_facets ON cat_idx USING BITMAP (brand, in_stock)",
        )
        .unwrap();

        // 800 rows with 450 distinct price_exact values (well past old 256 cap).
        let mut vals = Vec::with_capacity(800);
        for id in 1..=800_i64 {
            let exact = (id * 7) % 450;
            let banded = (id * 53) % 3400;
            let brand = match id % 5 {
                0 => "'Alpha'",
                1 => "'Beta'",
                2 => "'Gamma'",
                3 => "'Delta'",
                _ => "'Epsilon'",
            };
            let stock = id % 3 != 0;
            vals.push(format!("({id}, {exact}, {banded}, {brand}, {stock})"));
        }
        for tbl in ["cat_idx", "cat_plain"] {
            execute_sql(&e, &format!("INSERT INTO {tbl} VALUES {}", vals.join(","))).unwrap();
        }
        e.checkpoint_flushing().unwrap();
        drop(e);

        // Reopen from v2 segments on disk and verify queries + plans.
        let e = Engine::open(vfs.clone(), EngineConfig::default()).unwrap();

        let queries: &[(&str, Option<&str>)] = &[
            // High-cardinality unbanded bitmap ranges (> 256 distinct values in domain!)
            (
                "SELECT COUNT(*) FROM {t} WHERE price_exact >= 50 AND price_exact <= 350",
                Some("BitmapScan"),
            ),
            (
                "SELECT brand, COUNT(*) FROM {t} WHERE price_exact > 100 AND price_exact < 300 GROUP BY brand ORDER BY brand ASC",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_exact <= 20",
                Some("BitmapScan"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_exact >= 400 AND in_stock = true",
                Some("BitmapScan"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_exact > 300 AND price_exact < 100",
                Some("Empty"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_exact >= 9000",
                Some("Empty"),
            ),
            // Wide banded bitmap ranges spanning ~24 interior bands + edge bands.
            (
                "SELECT COUNT(*) FROM {t} WHERE price_banded >= 350 AND price_banded <= 2850",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT brand, COUNT(*) FROM {t} WHERE price_banded >= 350 AND price_banded <= 2850 GROUP BY brand ORDER BY brand ASC",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT in_stock, COUNT(*) FROM {t} WHERE price_banded >= 350 AND price_banded <= 2850 AND brand = 'Alpha' GROUP BY in_stock ORDER BY in_stock ASC",
                Some("BitmapFacetAggregate"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_banded <= 50",
                Some("BandedBitmapCount"),
            ),
            (
                "SELECT COUNT(*) FROM {t} WHERE price_banded >= 3100",
                Some("BandedBitmapCount"),
            ),
        ];

        for (tpl, expected_plan) in queries {
            let q_idx = tpl.replace("{t}", "cat_idx");
            let q_plain = tpl.replace("{t}", "cat_plain");
            if let Some(want) = expected_plan {
                let plan = match execute_sql(&e, &format!("EXPLAIN {q_idx}")).unwrap() {
                    SqlResult::Explain(p) => p,
                    other => panic!("expected Explain, got {other:?}"),
                };
                assert!(
                    plan.contains(want),
                    "[{storage}] expected `{want}` in EXPLAIN for `{q_idx}`, got:\n{plan}"
                );
            }
            assert_eq!(
                query_rows(&e, &q_idx),
                query_rows(&e, &q_plain),
                "[{storage}] post-reopen mismatch on: {q_idx}"
            );
        }

        // Capture older read-only snapshot, then mutate across range boundaries (uncommitted & committed).
        let ro = e.begin_read_only();
        let mut rw = e.begin();
        for tbl in ["cat_idx", "cat_plain"] {
            execute_sql_in_txn(
                &mut rw,
                &format!("UPDATE {tbl} SET price_exact = 250, price_banded = 1500 WHERE id IN (1, 2, 29, 31)"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!(
                    "UPDATE {tbl} SET price_exact = 10, price_banded = 10 WHERE id IN (10, 20)"
                ),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!("DELETE FROM {tbl} WHERE id IN (50, 100, 150)"),
            )
            .unwrap();
            execute_sql_in_txn(
                &mut rw,
                &format!("INSERT INTO {tbl} VALUES (901, 222, 1750, 'Alpha', true), (902, 5, 3300, 'Beta', false)"),
            )
            .unwrap();
        }
        // Check uncommitted own writes.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "cat_idx");
            let q_plain = tpl.replace("{t}", "cat_plain");
            let a = match execute_sql_in_txn(&mut rw, &q_idx).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
            let b = match execute_sql_in_txn(&mut rw, &q_plain).unwrap() {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("expected Query, got {other:?}"),
            };
            assert_eq!(a, b, "[{storage}] uncommitted mismatch on: {q_idx}");
        }
        rw.commit().unwrap();

        // Older snapshot stays isolated.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "cat_idx");
            let q_plain = tpl.replace("{t}", "cat_plain");
            let a = rizzdb_query::execute_sql_query_with_stats(&ro, &q_idx)
                .unwrap()
                .0
                .to_rows();
            let b = rizzdb_query::execute_sql_query_with_stats(&ro, &q_plain)
                .unwrap()
                .0
                .to_rows();
            assert_eq!(a, b, "[{storage}] historical snapshot mismatch on: {q_idx}");
        }
        drop(ro);

        // Fresh snapshot sees post-commit state.
        for (tpl, _) in queries {
            let q_idx = tpl.replace("{t}", "cat_idx");
            let q_plain = tpl.replace("{t}", "cat_plain");
            assert_eq!(
                query_rows(&e, &q_idx),
                query_rows(&e, &q_plain),
                "[{storage}] post-commit mismatch on: {q_idx}"
            );
        }
    }
}
