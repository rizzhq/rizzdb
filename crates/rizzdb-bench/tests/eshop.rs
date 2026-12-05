#![allow(clippy::disallowed_methods)] // a real directory and a CSV file, like the harness
//! Phase 18: the e-shop workload's smoke test (every operation runs, no lost stock update) and
//! the analytics queries against a client-side computation.

use std::sync::Arc;

use rizzdb_bench::eshop;
use rizzdb_core::Value;
use rizzdb_txn::Engine;

fn engine() -> Engine {
    let vfs = Arc::new(rizzdb_log::SimVfs::new(7));
    Engine::create(
        vfs,
        eshop::config(rizzdb_txn::EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..rizzdb_txn::EngineConfig::default()
        }),
    )
    .expect("create")
}

#[test]
fn eshop_runs_every_operation_and_loses_no_stock_update() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 7);
    let first_order = shop.next_order.load(std::sync::atomic::Ordering::Relaxed);
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 4,
        ops: Some(60),
        seed: 7,
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    for op in eshop::Op::ALL {
        let st = report
            .ops
            .iter()
            .find(|(o, _)| *o == op)
            .unwrap_or_else(|| panic!("{} never ran", op.name()));
        assert!(st.1.count > 0, "{}", op.name());
    }
    let checkout = &report
        .ops
        .iter()
        .find(|(o, _)| *o == eshop::Op::Checkout)
        .unwrap()
        .1;
    assert!(checkout.count > checkout.skipped, "some checkout committed");
    assert_eq!(eshop::check_stock(&engine, &shop, first_order), 1_000);
    // Phase 24b item 0 (decision 12): about 10 % of the products load out of stock.
    let out = shop.initial_stock.iter().filter(|s| **s == 0).count();
    assert!((60..=140).contains(&out), "{out} of 1000 out of stock");
    assert!(
        report.in_stock_fraction > 0.8 && report.in_stock_fraction < 1.0,
        "{}",
        report.in_stock_fraction
    );
    // Phase 22 exit 5: checkout and price_stock need no emulation.
    assert!(
        eshop::EMULATIONS
            .iter()
            .all(|(op, _)| *op != "checkout" && *op != "price_stock"),
        "{:?}",
        eshop::EMULATIONS
    );
}

/// Review of Phase 24b item 0: in `--ops` mode the window is the whole run, so the facet
/// reads' root captures equal the roots their requests name exactly (pre shape: five, plus
/// brand and the stock band when drawn; one per `facet_global`), and the per-op line was
/// about 6. Item 10 (post shape): exactly 1. The derived-column lines count the run's price changes and stock commits.
#[test]
fn ops_mode_counts_every_facet_root_capture() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 19);
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 2,
        ops: Some(600),
        seed: 19,
        analytics: false,
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    let count = |op: eshop::Op| {
        report
            .ops
            .iter()
            .find(|(o, _)| *o == op)
            .map_or(0, |(_, st)| st.count)
    };
    // Six operation kinds cycled: 100 facet operations per client.
    assert_eq!(count(eshop::Op::Facet), 200);
    assert_eq!(count(eshop::Op::FacetGlobal), 200);
    assert_eq!(report.facet_root_captures, report.facet_roots_expected);
    #[allow(clippy::cast_precision_loss)]
    let exact = (report.facet_roots_expected - 200) as f64 / 200.0;
    eprintln!("facet roots captured/op: {exact:.3}");
    assert!(
        (report.facet_roots_per_op - exact).abs() < 1e-9,
        "{} against {exact}",
        report.facet_roots_per_op
    );
    // Phase 24b item 10 (exit 5, deterministic): one capture per facet operation (pre: about
    // 6).
    assert!(
        (report.facet_roots_per_op - 1.0).abs() < 1e-9,
        "{}",
        report.facet_roots_per_op
    );
    assert!(
        report.price_changes > 0 && report.stock_commits > 0,
        "{report:?}"
    );
    assert!(
        report.facet_dirty_inserts[6] <= report.stock_commits,
        "{:?}",
        report.facet_dirty_inserts
    );
    // Review of items 9–10 (M2): the per-position change ratios and prune installs, in the
    // text and as one JSON line; the plain positions never change their codes.
    let text = eshop::render(&report, std::time::Duration::ZERO);
    assert!(text.contains("facet change ratio per position"), "{text}");
    assert!(text.contains("facet prune installs per position"), "{text}");
    let json = text
        .lines()
        .find_map(|l| l.strip_prefix("facet positions json: "))
        .expect("the json line");
    let json: serde_json::Value = serde_json::from_str(json).expect("json");
    let ratio = json["change_ratio"].as_array().expect("ratios");
    assert_eq!(ratio.len(), 7);
    assert!(ratio[..5].iter().all(|r| r.as_f64() == Some(0.0)), "{json}");
    assert!(ratio[5].as_f64().unwrap() > 0.0, "{json}");
    assert_eq!(json["prune_installs"].as_array().unwrap().len(), 7);
}

/// Phase 23 item 13 (exit 8): after a run (orders inserted by checkouts), the history query
/// through `orders_customer_created` returns, for every customer, the customer's orders sorted
/// by `created` descending (ties in `RowId` order) and cut at 20, as a client-side sort of a
/// scan does, and it fetches at most 20 rows plus the ties at the cut.
#[test]
fn history_equals_a_client_side_sort() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 11);
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 2,
        ops: Some(200),
        seed: 11,
        ..eshop::EshopOpts::default()
    };
    eshop::run(&engine, &shop, &opts);
    let tx = engine.begin_read_only();
    let mut orders = tx.scan(shop.orders).expect("scan");
    drop(tx);
    // The scan is in `RowId` order; a stable sort keeps it among equal `created`.
    orders.sort_by(|(_, a), (_, b)| b.values()[2].cmp(&a.values()[2]));
    let mut per_customer = std::collections::BTreeMap::<i64, Vec<Vec<Value>>>::new();
    for (_, row) in &orders {
        let Value::Int64(c) = row.values()[1] else {
            panic!("customer")
        };
        per_customer
            .entry(c)
            .or_default()
            .push(row.values().to_vec());
    }
    let (mut checked, mut cut) = (0, 0);
    for (customer, rows) in &per_customer {
        let (got, fetched) = eshop::history_of(&engine, *customer);
        let want: Vec<Vec<Value>> = rows.iter().take(20).cloned().collect();
        assert_eq!(got, want, "history of customer {customer}");
        let ties = rows
            .iter()
            .skip(20)
            .take_while(|r| rows.len() > 20 && r[2] == rows[19][2])
            .count();
        assert!(
            fetched <= 20 + ties,
            "customer {customer}: {fetched} rows fetched"
        );
        checked += 1;
        cut += usize::from(rows.len() > 20);
    }
    // No customer without orders is asked here; one with none returns nothing.
    assert!(eshop::history_of(&engine, -1).0.is_empty());
    assert!(
        checked > 100 && cut > 0,
        "{checked} customers, {cut} cut at 20"
    );
    assert!(eshop::EMULATIONS.iter().all(|(op, _)| *op != "history"));
}

/// Phase 24 item 0a ("E-shop facet v2"): the client-side facet emulation equals counts
/// computed from a scan of the products, for drawn queries and for queries with every
/// selection at once, after a run whose price changes left rows in the price-band index's
/// dirty set. Item 10: the engine call (`facet_of`, one `rizzdb_query::facets` on the bitmap
/// path) equals the emulation and the oracle, and reads at most the dirty rows for rechecks.
#[test]
fn facet_emulation_equals_a_scan_oracle() {
    use rand::SeedableRng;
    let engine = engine();
    let shop = eshop::setup(&engine, 2_000, 13);
    let opts = eshop::EshopOpts {
        products: 2_000,
        clients: 2,
        ops: Some(120),
        seed: 13,
        analytics: false,
        ..eshop::EshopOpts::default()
    };
    eshop::run(&engine, &shop, &opts);
    let tx = engine.begin_read_only();
    let products: Vec<Vec<i64>> = tx
        .scan(shop.products)
        .expect("scan")
        .into_iter()
        .map(|(_, row)| {
            // brand, category, color, size, material, price, stock (Phase 24b item 10: no
            // derived columns; the oracle bands price and stock with its own search).
            let mut r = [1, 2, 3, 4, 5, 6, 7]
                .map(|c| match &row.values()[c] {
                    Value::Int64(v) => *v,
                    Value::Decimal(d) => d.units(),
                    other => panic!("column {c}: {other:?}"),
                })
                .to_vec();
            let band = |bounds: &[i64], v: i64| bounds.iter().filter(|b| **b <= v).count();
            r[5] = i64::try_from(band(&eshop::PRICE_BOUNDS, r[5])).unwrap();
            r[6] = i64::try_from(band(&[1], r[6])).unwrap();
            r
        })
        .collect();
    drop(tx);
    let oracle = |q: &eshop::FacetDraw| {
        let sel = |s: &[i64], v: i64| s.is_empty() || s.contains(&v);
        let mut counts: [std::collections::BTreeMap<i64, usize>; 4] = Default::default();
        let mut matched = 0;
        for r in &products {
            if r[1] != q.category || q.brand.is_some_and(|b| r[0] != b) {
                continue;
            }
            // Phase 24b: the in-stock selection is on no counted column.
            if q.in_stock && r[6] != 1 {
                continue;
            }
            let (c, s, b) = (
                sel(&q.colors, r[2]),
                sel(&q.sizes, r[3]),
                sel(&q.price_bands, r[5]),
            );
            for (k, keep) in [(0, s && b), (1, c && b), (2, c && s && b), (3, c && s)] {
                if keep {
                    *counts[k].entry(r[k + 2]).or_default() += 1;
                }
            }
            matched += usize::from(c && s && b);
        }
        (matched, counts.map(|m| m.into_iter().collect::<Vec<_>>()))
    };
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(13);
    let mut in_stock_rng = rand_chacha::ChaCha8Rng::seed_from_u64(14);
    let mut draws: Vec<eshop::FacetDraw> = (0..300)
        .map(|_| eshop::draw_facet(&shop, &mut rng, &mut in_stock_rng))
        .collect();
    // The draws' shape (review of items 0a–0b): at most two distinct colors in 0..20, none or
    // two or three adjacent price bands in 0..10, at most one size in 0..12.
    for q in &draws {
        let in_range = |v: &[i64], n: i64| v.iter().all(|x| (0..n).contains(x));
        assert!(q.colors.len() <= 2 && in_range(&q.colors, 20), "{q:?}");
        assert!(q.colors.len() < 2 || q.colors[0] != q.colors[1], "{q:?}");
        assert!(
            matches!(q.price_bands.len(), 0 | 2 | 3) && in_range(&q.price_bands, 10),
            "{q:?}"
        );
        assert!(q.price_bands.windows(2).all(|w| w[1] == w[0] + 1), "{q:?}");
        assert!(q.sizes.len() <= 1 && in_range(&q.sizes, 12), "{q:?}");
    }
    // Phase 24b: the in-stock selection in about half the draws.
    let in_stock = draws.iter().filter(|q| q.in_stock).count();
    assert!(
        (100..=200).contains(&in_stock),
        "{in_stock} of 300 in stock"
    );
    // Every selection at once, with and without the brand, on the largest categories.
    for category in 0..4 {
        for brand in [None, Some(0), Some(1)] {
            draws.push(eshop::FacetDraw {
                category,
                brand,
                colors: vec![3, 7],
                price_bands: vec![4, 5, 6],
                sizes: vec![2],
                in_stock: true,
            });
        }
    }
    let (mut selected, mut nonempty, mut removed) = (0, 0, 0);
    // `|R − W|` lies within `⋃ D` of the facet index's positions (a read-only transaction).
    let dirty: usize = engine
        .index_dirty_lens_by_position(shop.facet)
        .unwrap()
        .iter()
        .map(|n| usize::try_from(*n).unwrap())
        .sum();
    assert!(eshop::EMULATIONS.iter().all(|(op, _)| *op != "facet"));
    for q in &draws {
        let emulated = eshop::facet_emulated(&engine, &shop, q);
        let (matched, counts) = oracle(q);
        assert_eq!(
            (emulated.matched, &emulated.counts),
            (matched, &counts),
            "{q:?}"
        );
        assert!(emulated.rows_fetched >= emulated.matched, "{q:?}");
        let got = eshop::facet_of(&engine, &shop, q);
        assert_eq!(
            (got.matched, &got.counts),
            (matched, &counts),
            "engine: {q:?}"
        );
        assert!(
            got.rows_fetched <= dirty,
            "{q:?}: {} of {dirty}",
            got.rows_fetched
        );
        selected +=
            usize::from(!q.colors.is_empty() || !q.price_bands.is_empty() || !q.sizes.is_empty());
        nonempty += usize::from(got.matched > 0);
        // The in-stock selection removes rows (decision 12: about 10 % out of stock).
        if q.in_stock {
            let all = oracle(&eshop::FacetDraw {
                in_stock: false,
                ..q.clone()
            });
            removed += usize::from(all.0 > matched);
        }
    }
    assert!(
        selected > 50 && nonempty > 50 && removed > 10,
        "{selected} with selections, {nonempty} non-empty, {removed} narrowed by the in-stock selection"
    );
    assert!(
        engine.index_dirty_inserts_by_position(shop.facet).unwrap()
            [usize::from(eshop::position::PRICE)]
            > 0,
        "price changes crossed bands at the price position"
    );
}

/// Review of items 0a–0b: the facet emulation on six products whose values are set by hand,
/// with the expected counts written out (not derived from the exclusion rule): filters
/// category 1 and brand 1, selections colors {3, 7} and size 2 (two columns at once). Phase
/// 24b item 0: product 1 is out of stock, and the same query with the in-stock selection
/// leaves it out of every count.
#[test]
fn facet_emulation_matches_hand_computed_counts() {
    let engine = engine();
    let shop = eshop::setup(&engine, 6, 17);
    // (brand, category, color, size, material, price band, stock band) of products 0..6.
    let products: [[i64; 7]; 6] = [
        [1, 1, 3, 2, 5, 4, 1], // in both selections
        [1, 1, 7, 2, 5, 5, 0], // in both selections, out of stock
        [1, 1, 3, 1, 6, 4, 1], // color selected, size not
        [2, 1, 3, 2, 6, 9, 1], // other brand: filtered out
        [1, 1, 9, 2, 5, 4, 1], // size selected, color not
        [1, 2, 3, 2, 5, 4, 1], // other category: filtered out
    ];
    let mut tx = engine.begin();
    for (id, values) in products.iter().enumerate() {
        let (rid, _) = tx
            .get_by_pk(shop.products, &[Value::Int64(i64::try_from(id).unwrap())])
            .expect("read")
            .expect("product");
        let mut changes: Vec<(rizzdb_core::ColumnId, Value)> = [1_u16, 2, 3, 4, 5]
            .iter()
            .zip(values)
            .map(|(c, v)| (rizzdb_core::ColumnId::new(*c), Value::Int64(*v)))
            .collect();
        // Phase 24b item 10: a price inside the band (60.00 in band 4, 80.00 in 5, 600.00 in
        // 9) and a stock in the stock band, set on `price` (slot 6) and `stock` (slot 7).
        let cents = match values[5] {
            4 => 6_000,
            5 => 8_000,
            _ => 60_000,
        };
        changes.push((
            rizzdb_core::ColumnId::new(6),
            Value::decimal(cents, 2).unwrap(),
        ));
        changes.push((rizzdb_core::ColumnId::new(7), Value::Int64(100 * values[6])));
        tx.update_columns(shop.products, rid, &changes)
            .expect("update");
    }
    tx.commit().expect("commit");
    let q = eshop::FacetDraw {
        category: 1,
        brand: Some(1),
        colors: vec![3, 7],
        price_bands: Vec::new(),
        sizes: vec![2],
        in_stock: false,
    };
    let got = eshop::facet_emulated(&engine, &shop, &q);
    // Item 10: the engine call answers the same counts.
    let engine_got = eshop::facet_of(&engine, &shop, &q);
    assert_eq!(
        (engine_got.matched, &engine_got.counts),
        (got.matched, &got.counts)
    );
    assert_eq!(got.matched, 2, "products 0 and 1");
    assert_eq!(
        got.counts,
        [
            // colors under size 2: products 0, 1, 4
            vec![(3, 1), (7, 1), (9, 1)],
            // sizes under colors {3, 7}: products 0, 1, 2
            vec![(1, 1), (2, 2)],
            // materials under both: products 0, 1
            vec![(5, 2)],
            // price bands under both (no band selection): products 0, 1
            vec![(4, 1), (5, 1)],
        ]
    );
    // Whichever filter goes to the index (brand 1 or category 1), it holds five products.
    assert_eq!(got.rows_fetched, 5);
    // Phase 24b item 0: the in-stock selection leaves product 1 out.
    let q = eshop::FacetDraw {
        in_stock: true,
        ..q
    };
    let got = eshop::facet_emulated(&engine, &shop, &q);
    let engine_got = eshop::facet_of(&engine, &shop, &q);
    assert_eq!(
        (engine_got.matched, &engine_got.counts),
        (got.matched, &got.counts)
    );
    assert_eq!(got.matched, 1, "product 0");
    assert_eq!(
        got.counts,
        [
            // colors under size 2, in stock: products 0, 4
            vec![(3, 1), (9, 1)],
            // sizes under colors {3, 7}, in stock: products 0, 2
            vec![(1, 1), (2, 1)],
            // materials under both, in stock: product 0
            vec![(5, 1)],
            // price bands under both, in stock: product 0
            vec![(4, 1)],
        ]
    );
    assert_eq!(got.rows_fetched, 5);
}

/// Phase 24 exit 7 (item 8a): the plans of the analytics queries Q1–Q3 are unchanged by the
/// bitmap planner (`order_lines` is column-primary with no bitmap index), as recorded before
/// item 8a.
#[test]
fn analytics_plans_are_unchanged() {
    let engine = engine();
    let shop = eshop::setup(&engine, 200, 3);
    drop(shop);
    let tx = engine.begin_read_only();
    let plans: Vec<String> = eshop::analytics_query_defs(20_000 - 6)
        .iter()
        .map(|q| rizzdb_query::explain(&tx, q).unwrap().to_string())
        .collect();
    assert_eq!(
        plans,
        [
            "HashAggregate group=[] aggs=[sum(amount)]\n  TableColumnsScan order_lines\n",
            "HashAggregate group=[category] aggs=[sum(amount)]\n  TableColumnsScan order_lines\n",
            "HashAggregate group=[category] aggs=[sum(amount)]\n  TableColumnsScan order_lines pushdown=day in [date'2024-09-28', +∞)\n",
        ]
    );
}

#[test]
fn analytics_queries_match_a_client_side_computation() {
    let dir = std::env::temp_dir().join(format!("rizzdb-eshop-analytics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let csv = dir.with_extension("csv");
    let report = eshop::analytics(&dir, 50_000, Some(&csv), 3);
    // Recompute from the CSV.
    let text = std::fs::read_to_string(&csv).expect("csv");
    let (mut total, mut per_cat, mut recent) = (
        0_i128,
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    );
    for line in text.lines().skip(1) {
        let v: Vec<i64> = line.split(',').map(|x| x.parse().unwrap()).collect();
        total += i128::from(v[6]);
        *per_cat.entry(v[3]).or_insert(0_i128) += i128::from(v[6]);
        if v[7] >= report.from_day {
            *recent.entry(v[3]).or_insert(0_i128) += i128::from(v[6]);
        }
    }
    let check = |m: &std::collections::BTreeMap<i64, i128>| -> i128 {
        m.iter().map(|(c, s)| i128::from(c + 2) * s).sum()
    };
    assert_eq!(report.checks, [total, check(&per_cat), check(&recent)]);
    // The query helper agrees with itself on a fresh open (same numbers as the report).
    let vfs = Arc::new(rizzdb_log::StdVfs::new(&dir).expect("dir"));
    let engine = Engine::open(
        vfs,
        eshop::config(rizzdb_txn::EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..rizzdb_txn::EngineConfig::default()
        }),
    )
    .expect("open");
    let [q1, _, _] = eshop::analytics_queries(&engine, report.from_day);
    assert_eq!(q1, vec![(-1, i64::try_from(total).unwrap())]);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&csv);
    let _ = Value::Null;
}

/// Phase 25 (item A0, exit 3): `eshop-analytics` completes at a small scale with its counter
/// lines, Q1–Q3 equal to a scan oracle (every line read back, summed here), and the
/// group-size histogram counting every line once. Since item A6a the compacted table's one
/// deep group is scanned in bulk slices: nothing merged, no run cell boxed, values decoded per
/// row exactly the slots each query reads (Q3: its filter over every line, then its output
/// slots at the kept lines).
#[test]
fn eshop_analytics_completes_at_small_scale() {
    let dir = std::env::temp_dir().join(format!("rizzdb-eshop-a0-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let lines = 30_000;
    let report = eshop::analytics(&dir, lines, None, 5);
    let n = u64::try_from(lines).unwrap();
    for (q, s) in report.scan.iter().enumerate() {
        assert_eq!(s.rows_examined, n, "Q{}", q + 1);
        assert_eq!(
            (s.rows_merged, s.rows_local, s.rows_skipped, s.rows_bulk),
            (0, 0, 0, n),
            "Q{}: bulk slices only",
            q + 1
        );
        assert!(s.groups_total >= 1 && s.groups_bulk == s.groups_total);
        // Item A6b: no own write, so the stream moves or appends every chunk.
        assert_eq!(s.stream_rows_per_row, 0, "Q{}", q + 1);
        assert_eq!(
            s.stream_rows_moved + s.stream_rows_bulk,
            s.rows_emitted,
            "Q{}",
            q + 1
        );
        assert_eq!(s.values_boxed, 0, "Q{}", q + 1);
        assert!(s.chunks_read > 0);
    }
    // Values decoded per row: the slots each query reads (Q3: day, category and amount).
    eprintln!("{}", report.counter_lines());
    let slots: Vec<u64> = report.scan.iter().map(|s| s.values_decoded).collect();
    assert_eq!(&slots[..2], &[n, 2 * n]);
    // Q3 decodes its filter's `day` over every line, then gathers its two other output slots
    // (`category`, `amount`) at the kept lines (fewer than an eighth of each slice); since
    // item A7 the output `day` comes from the filter's decoded values, not decoded again.
    assert_eq!(
        (report.scan[0].rows_emitted, report.scan[1].rows_emitted),
        (n, n)
    );
    // Exit 3 (item A6b) was the fused check at the default work batch. These scans' columns
    // are small against the block cache, so their chunks are read through it, fully checked
    // at the read (ADR-0034, amendment of 2026-12-05, a scan's chunks): no fused check runs
    // or is abandoned, and the slots decoded whole count as checked (Q1's, Q2's, Q3's filter
    // slot; Q3's two gathered output slots count nothing).
    let checked: Vec<u64> = report
        .scan
        .iter()
        .map(|s| s.values_checked_fused + s.values_checked_cached)
        .collect();
    assert_eq!(&checked[..2], &[n, 2 * n]);
    assert!(
        n <= checked[2] && checked[2] * 100 <= n * 101,
        "Q3 checked {}",
        checked[2]
    );
    for s in &report.scan {
        assert_eq!((s.values_checked_fused, s.fused_abandoned), (0, 0));
    }
    let f = report.scan[2].rows_emitted;
    assert!(f > 0 && f < n / 10, "Q3 keeps about 7 of 365 days: {f}");
    assert_eq!(
        slots[2],
        n + 2 * f,
        "Q3: the filter over every line, two slots gathered at the kept lines (A7)"
    );
    let lines_text = report.counter_lines();
    assert!(
        lines_text.contains("Q3 selected fraction: 0.0"),
        "{lines_text}"
    );
    assert!(lines_text.contains("Q2 (rows_bulk + rows_skipped) / rows_examined: 1.0000"));
    assert!(report.peak_rss_kib > 0);
    // Every line in exactly one group: the bins hold the table's `lines` entries,
    // Σ n_k 2^k ≤ lines < Σ n_k 2^(k+1); after `lsm_compact_all` the groups are deep (Phase
    // 25a: 30 000 lines are one group, below the deep target of 65 536).
    let h = &report.histogram;
    let low: u64 = h.iter().enumerate().map(|(k, n)| n << k).sum();
    let high: u64 = h.iter().enumerate().map(|(k, n)| n << (k + 1)).sum();
    assert!(low <= n && n < high, "{h:?}");
    assert!(h[..12].iter().all(|b| *b == 0), "deep groups: {h:?}");
    // Bytes per row on disk (exit 3): the row tree's runs, within every tree's.
    let [rows_b, all_b] = report.bytes_per_row();
    assert!(rows_b > 1.0 && rows_b <= all_b, "{rows_b} {all_b}");
    assert!(report.counter_lines().contains("bytes per row on disk: "));
    // The scan oracle: every line read back through the row path, summed here.
    let vfs = Arc::new(rizzdb_log::StdVfs::new(&dir).expect("dir"));
    let engine = Engine::open(
        vfs,
        eshop::config(rizzdb_txn::EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..rizzdb_txn::EngineConfig::default()
        }),
    )
    .expect("open");
    let tx = engine.begin_read_only();
    let t = tx.table("order_lines").unwrap();
    let units = |v: &Value| match v {
        Value::Decimal(d) => i128::from(d.units()),
        other => panic!("{other:?}"),
    };
    let (mut total, mut per_cat, mut recent) = (
        0_i128,
        std::collections::BTreeMap::<i64, i128>::new(),
        std::collections::BTreeMap::<i64, i128>::new(),
    );
    let from = eshop_day(report.from_day);
    for (_, row) in tx.scan(t).unwrap() {
        let v = row.values();
        let (Value::Int64(c), a) = (&v[3], units(&v[6])) else {
            panic!("{v:?}")
        };
        total += a;
        *per_cat.entry(*c).or_default() += a;
        if v[7] >= from {
            *recent.entry(*c).or_default() += a;
        }
    }
    let check = |m: &std::collections::BTreeMap<i64, i128>| -> i128 {
        m.iter().map(|(c, s)| i128::from(c + 2) * s).sum()
    };
    assert_eq!(report.checks, [total, check(&per_cat), check(&recent)]);
    drop(tx);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 27 item 27a/1: `eshop-analytics --reuse --only-query 3` runs Q3 alone, warm only (no
/// cold pass, no other query), and its result and counters equal those of the full run's Q3
/// on the same database; the other queries' fields stay zero.
#[test]
fn eshop_analytics_only_query_equals_the_full_run() {
    let dir = std::env::temp_dir().join(format!("rizzdb-eshop-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let lines = 20_000;
    let full = eshop::analytics(&dir, lines, None, 9);
    let reused = eshop::analytics_reuse(&dir, lines, None);
    assert_eq!(reused.checks, full.checks, "--reuse equals the loading run");
    let only = eshop::analytics_reuse(&dir, lines, Some(2));
    assert_eq!(only.checks[2], full.checks[2], "Q3's result");
    assert_eq!(only.checks[..2], [0, 0], "Q1 and Q2 did not run");
    assert_eq!(only.scan[2], full.scan[2], "Q3's counters");
    assert!(only.scan[2].rows_emitted > 0);
    assert_eq!(
        only.scan[..2],
        [rizzdb_txn::ScanStats::default(); 2],
        "no Q1 or Q2 scan"
    );
    let zero = std::time::Duration::ZERO;
    assert_eq!(only.cold, [zero; 3], "no cold pass");
    assert!(!only.caches_dropped);
    assert_eq!(only.warm_median[..2], [zero, zero]);
    assert!(only.warm_median[2] > zero && only.warm[2] > zero);
    // Only Q3's scans ran in the process's only-query phase: 1 + WARM_RUNS + 1 captured.
    let (_, captured) =
        rizzdb_txn::capture_scan_stats(|| eshop::analytics_reuse(&dir, lines, Some(2)));
    let passes = u64::try_from(eshop::WARM_RUNS + 2).unwrap();
    assert_eq!(captured.rows_emitted, passes * full.scan[2].rows_emitted);
    assert_eq!(captured.rows_examined, passes * full.scan[2].rows_examined);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 27 item 27a/1: `scan-costs`' Q3 step replicas at a small scale. The replica's chunks
/// equal the real scan's rows (asserted inside), its counts are the table's (every line
/// examined in slices of at most 1 024 sequences, the kept rows Q3's), and the steps are
/// finite with a positive sum; the copies for the other work batches sit beside the table.
#[test]
fn scan_costs_q3_steps_at_small_scale() {
    let dir = std::env::temp_dir().join(format!("rizzdb-scan-costs-{}", std::process::id()));
    let copies =
        ["wb65536", "wb64"].map(|w| std::path::PathBuf::from(format!("{}.{w}", dir.display())));
    let clean = || {
        let _ = std::fs::remove_dir_all(&dir);
        for c in &copies {
            let _ = std::fs::remove_dir_all(c);
        }
    };
    clean();
    std::fs::create_dir_all(&dir).expect("dir");
    let lines = 30_000_i64;
    let costs = rizzdb_bench::scan_costs::scan_costs(&dir, lines, 1, 5);
    let q3 = &costs.q3;
    let n = u64::try_from(lines).unwrap();
    assert_eq!(q3.lines, n);
    assert!(q3.groups >= 1 && q3.slices >= q3.groups);
    assert!(
        q3.calls >= n.div_ceil(1_024) && q3.slices >= q3.calls,
        "calls {} slices {}",
        q3.calls,
        q3.slices
    );
    assert!(
        q3.kept > 0 && q3.kept < n / 10,
        "Q3 keeps about 7 of 365 days: {}",
        q3.kept
    );
    assert!(q3.batches >= 1);
    assert!(q3.steps_ms.iter().all(|s| s.is_finite()), "{q3:?}");
    assert!(q3.sum_ms > 0.0 && q3.q3_ms > 0.0 && q3.scan_ms.iter().all(|s| *s > 0.0));
    let total: f64 = q3.steps_ms.iter().sum();
    assert!((total - q3.sum_ms).abs() < 1e-9);
    // Cumulative passes: each step is the difference of two (the first is the first pass).
    assert!((q3.steps_ms[0] - q3.passes_ms[0]).abs() < 1e-12);
    let table = q3.table();
    for name in rizzdb_bench::scan_costs::Q3_STEPS {
        assert!(table.contains(name), "{table}");
    }
    assert!(table.contains("sum / measured = "), "{table}");
    assert!(
        copies.iter().all(|c| c.is_dir()),
        "the other work batches' copies"
    );
    clean();
}

/// The `Date` value of an e-shop day number (the analytics table's `day`).
fn eshop_day(day: i64) -> Value {
    Value::date_days(i32::try_from(day).expect("day")).expect("date")
}

/// Phase 25 (item A0, decision 16; finding R2-L10): `--analytics-rate R` paces the analytics
/// thread at `R` queries per second from a fixed start, skipping (not bursting) a slot whose
/// start passed while a query ran; the queries' scans are captured per query.
#[test]
fn eshop_paced_analytics_runs_at_its_rate() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 11);
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 1,
        rate: Some(50.0),
        seconds: 2.0,
        warmup: 0.5,
        seed: 11,
        analytics_rate: Some(10.0),
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    let analytics = report
        .ops
        .iter()
        .find(|(o, _)| *o == eshop::Op::Analytics)
        .map_or(0, |(_, st)| st.count);
    // 10/s over 2 s: about 20 queries, never a burst above the slots of the window.
    assert!(
        (10..=22).contains(&analytics),
        "{analytics} analytics queries in 2 s at 10/s"
    );
    assert!(analytics + report.analytics_skipped <= 22);
    assert_eq!(report.analytics_rate, Some(10.0));
    assert!(report.analytics_scan.rows_examined > 0);
    // Phase 25a item A6a: the sum identity of the scan's paths.
    let a = &report.analytics_scan;
    assert_eq!(
        a.rows_examined,
        a.rows_bulk + a.rows_local + a.rows_merged + a.rows_skipped,
        "the scan's paths sum to the sequences examined"
    );
    let text = eshop::render(&report, std::time::Duration::ZERO);
    assert!(text.contains("analytics: paced at 10/s"), "{text}");
    assert!(text.contains("analytics (rows_bulk + rows_skipped) / rows_examined"));
    assert!(text.contains("order_lines group-size histogram"));
    assert!(report.lines_histogram.iter().sum::<u64>() > 0);
}

/// Phase 25 (item A0; review L2): far above the thread's capacity, a paced analytics thread
/// skips slots instead of bursting: the queries and the skipped slots together are the window's
/// slots (rate × window), and some are skipped. That a query runs at the first slot after the
/// previous one ended is the slot arithmetic's unit test
/// (`the_paced_analytics_slots_skip_instead_of_bursting`, Phase 30a item 23), and that its
/// latency counts from that slot's scheduled start is `slot_start`'s
/// (`a_paced_query_s_latency_counts_from_its_slot_s_start`); measured here, a bound on the
/// latency was the host's wake-up latency.
#[test]
fn eshop_paced_analytics_skips_above_its_capacity() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 13);
    let (rate, seconds) = (20_000.0, 2.0);
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 1,
        rate: Some(20.0),
        seconds,
        warmup: 0.5,
        seed: 13,
        analytics_rate: Some(rate),
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    let st = &report
        .ops
        .iter()
        .find(|(o, _)| *o == eshop::Op::Analytics)
        .expect("analytics ran")
        .1;
    #[allow(clippy::cast_precision_loss)]
    let slots = (st.count + report.analytics_skipped) as f64;
    let expected = rate * report.seconds;
    assert!(
        (slots - expected).abs() <= 0.05 * expected,
        "{} queries + {} skipped against {expected}",
        st.count,
        report.analytics_skipped
    );
    assert!(report.analytics_skipped > 0);
}

/// Review of Phase 24b items 9–10 (L4): the bands' bounds, pinned by hand. Six products of
/// category 1 at prices exactly on a bound and one cent below it (50.00 and 49.99, 10.00 and
/// 9.99, 500.00 and 499.99) and stocks 0, 1 and 2; two of category 2. The engine's counts and
/// the emulation's equal the counts written out here, with and without the in-stock
/// selection and with a price-band selection.
#[test]
fn facet_bands_are_pinned_at_their_bounds() {
    let engine = engine();
    let shop = eshop::setup(&engine, 8, 23);
    // (category, price in cents, stock) of products 0..8; brand, color, size, material 0.
    let products: [(i64, i64, i64); 8] = [
        (1, 5_000, 1),  // band 4, in stock (stock exactly on the bound)
        (1, 4_999, 0),  // band 3, out of stock
        (1, 1_000, 2),  // band 1, in stock
        (1, 999, 1),    // band 0, in stock
        (1, 50_000, 0), // band 9, out of stock
        (1, 49_999, 1), // band 8, in stock
        (2, 5_000, 1),
        (2, 4_999, 1),
    ];
    let mut tx = engine.begin();
    for (id, (category, cents, stock)) in products.iter().enumerate() {
        let (rid, _) = tx
            .get_by_pk(shop.products, &[Value::Int64(i64::try_from(id).unwrap())])
            .expect("read")
            .expect("product");
        let mut changes: Vec<(rizzdb_core::ColumnId, Value)> = [1_u16, 3, 4, 5]
            .iter()
            .map(|c| (rizzdb_core::ColumnId::new(*c), Value::Int64(0)))
            .collect();
        changes.push((rizzdb_core::ColumnId::new(2), Value::Int64(*category)));
        changes.push((
            rizzdb_core::ColumnId::new(6),
            Value::decimal(*cents, 2).unwrap(),
        ));
        changes.push((rizzdb_core::ColumnId::new(7), Value::Int64(*stock)));
        tx.update_columns(shop.products, rid, &changes)
            .expect("update");
    }
    tx.commit().expect("commit");
    let base = eshop::FacetDraw {
        category: 1,
        brand: None,
        colors: Vec::new(),
        price_bands: Vec::new(),
        sizes: Vec::new(),
        in_stock: false,
    };
    let check = |q: &eshop::FacetDraw, matched: usize, bands: &[(i64, usize)]| {
        for (what, got) in [
            ("engine", eshop::facet_of(&engine, &shop, q)),
            ("emulation", eshop::facet_emulated(&engine, &shop, q)),
        ] {
            assert_eq!(got.matched, matched, "{what}: {q:?}");
            assert_eq!(got.counts[3], bands, "{what} price bands: {q:?}");
        }
    };
    check(&base, 6, &[(0, 1), (1, 1), (3, 1), (4, 1), (8, 1), (9, 1)]);
    // In stock: products 0, 2, 3 and 5 (stock 1 is in stock, 0 is not).
    let in_stock = eshop::FacetDraw {
        in_stock: true,
        ..base.clone()
    };
    check(&in_stock, 4, &[(0, 1), (1, 1), (4, 1), (8, 1)]);
    // Bands 3 and 4: products 1 and 0 (49.99 and 50.00); the band counts leave out their own
    // selection.
    let selected = eshop::FacetDraw {
        price_bands: vec![3, 4],
        ..base
    };
    check(
        &selected,
        2,
        &[(0, 1), (1, 1), (3, 1), (4, 1), (8, 1), (9, 1)],
    );
}

/// Phase 25a item A2: `facet-plan` completes at a small scale; the two requests answer the same
/// counts (checked inside), every figure is measured, and the rule is the spec's.
#[test]
fn facet_plan_measure_completes_at_small_scale() {
    let engine = engine();
    let shop = eshop::setup(&engine, 1_000, 17);
    let r = eshop::facet_plan_measure(&engine, &shop, 200, 3);
    assert_eq!((r.ops, r.rounds), (200, 3));
    assert!(r.plan.iter().chain(&r.whole).all(|v| *v > 0.0), "{r:?}");
    assert!((r.d - (r.whole[0] - r.whole[1])).abs() < 1e-9);
    assert_eq!(r.fires, r.d > 0.0 && r.p >= 1_000.0 && r.p >= r.d / 2.0);
}

/// Phase 30b item 9: each cold query (Q1, Q2, Q3) runs on an engine opened for it after the
/// page cache was dropped, so Q2 and Q3 do not share Q1's engine: no block was read on the
/// engine when each cold query starts.
#[test]
fn each_cold_query_runs_on_a_freshly_opened_engine() {
    let dir = std::env::temp_dir().join(format!("rizzdb-eshop-cold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let report = eshop::analytics(&dir, 20_000, None, 4);
    assert_eq!(report.cold_prior_reads, [0; 3], "{report:?}");
    assert!(report.cold.iter().all(|d| !d.is_zero()), "{report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 30b item 9: `eshop-analytics --results R` writes each query's full result, every
/// row, as CSV in the shape DuckDB's `COPY … (HEADER)` writes (the input of
/// `scripts/bench/compare-results.py`); the rows equal a client-side computation over the
/// load's CSV, and the DuckDB SQL writes the three files beside them.
#[test]
fn analytics_writes_each_query_s_full_result_as_csv() {
    let dir = std::env::temp_dir().join(format!("rizzdb-eshop-results-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let csv = dir.with_extension("csv");
    let report = eshop::analytics(&dir, 30_000, Some(&csv), 6);
    let out = dir.with_extension("results");
    let written = eshop::write_results(&out, &report, None);
    assert_eq!(written.len(), 3);
    let (mut total, mut per_cat, mut recent) = (
        0_i64,
        std::collections::BTreeMap::<i64, i64>::new(),
        std::collections::BTreeMap::<i64, i64>::new(),
    );
    for line in std::fs::read_to_string(&csv).expect("csv").lines().skip(1) {
        let v: Vec<i64> = line.split(',').map(|x| x.parse().unwrap()).collect();
        total += v[6];
        *per_cat.entry(v[3]).or_default() += v[6];
        if v[7] >= report.from_day {
            *recent.entry(v[3]).or_default() += v[6];
        }
    }
    let rows = |m: &std::collections::BTreeMap<i64, i64>| -> String {
        let body: String = m.iter().map(|(c, s)| format!("{c},{s}\n")).collect();
        format!("category,sum\n{body}")
    };
    let read = |q: usize| std::fs::read_to_string(out.join(format!("q{q}.rizzdb.csv"))).unwrap();
    assert_eq!(read(1), format!("sum\n{total}\n"));
    assert_eq!(read(2), rows(&per_cat));
    assert_eq!(read(3), rows(&recent));
    assert!(per_cat.len() > 100 && !recent.is_empty(), "{per_cat:?}");
    assert_eq!(
        format!("{:?}", report.results),
        format!("rows [1, {}, {}]", per_cat.len(), recent.len())
    );
    let sql = eshop::duckdb_results_sql("/r", report.from_day);
    for q in 1..=3 {
        assert!(
            sql.contains(&format!("TO '/r/q{q}.duckdb.csv' (HEADER")),
            "{sql}"
        );
    }
    assert_eq!(sql.lines().count(), 3, "{sql}");
    assert!(sql.contains(&format!("WHERE day >= {} GROUP BY", report.from_day)));
    // With `--only-query`, the selected query's result alone.
    let only = eshop::analytics_reuse(&dir, 30_000, Some(1));
    let one = dir.with_extension("only");
    let written = eshop::write_results(&one, &only, Some(1));
    assert_eq!(written, vec![one.join("q2.rizzdb.csv")]);
    assert_eq!(
        std::fs::read_to_string(&written[0]).unwrap(),
        rows(&per_cat)
    );
    for p in [&dir, &out, &one] {
        let _ = std::fs::remove_dir_all(p);
    }
    let _ = std::fs::remove_file(&csv);
}

/// Phase 30b review of items 9–12, row 3 (mutant r7): in seconds mode the window starts after
/// the warm-up, so its counts leave out the load's maintenance and are at most the change
/// around `run`. With the tiny LSM settings the load itself flushes (7 times), so counts
/// taken from the engine's start would exceed that change. Timing does not decide the
/// outcome: the window lies inside the run whatever its length, and the counters only grow.
#[test]
fn a_seconds_window_counts_only_its_own_maintenance() {
    let counts = |engine: &Engine| {
        let st = engine.lsm_stats();
        [
            st.flushes,
            st.compactions,
            st.task_checkpoints + st.help_checkpoints,
        ]
    };
    let mut cfg = eshop::config(rizzdb_txn::EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..rizzdb_txn::EngineConfig::default()
    });
    cfg.lsm = rizzdb_txn::LsmConfig::tiny();
    let engine = Engine::create(Arc::new(rizzdb_log::SimVfs::new(29)), cfg).expect("create");
    let shop = eshop::setup(&engine, 1_000, 29);
    let before = counts(&engine);
    assert!(before[0] > 0, "the load flushed: {before:?}");
    let opts = eshop::EshopOpts {
        products: 1_000,
        clients: 1,
        seconds: 0.3,
        warmup: 0.1,
        seed: 3,
        analytics: false,
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    let after = counts(&engine);
    let w = report.window;
    let window = [w.flushes, w.compactions, w.checkpoints];
    for k in 0..3 {
        assert!(
            window[k] <= after[k] - before[k],
            "count {k}: window {window:?}, before {before:?}, after {after:?}"
        );
    }
    assert!(report.seconds >= 0.3, "{}", report.seconds);
}

/// The versions held by the e-shop's tables.
fn shop_versions(engine: &Engine, shop: &eshop::Eshop) -> u64 {
    [
        shop.products,
        shop.customers,
        shop.carts,
        shop.orders,
        shop.lines,
    ]
    .iter()
    .map(|t| engine.version_count(*t) as u64)
    .sum()
}

/// Phase 30b item 10 (spec "Harness and protocol", "Steady state"): the report holds the
/// measuring window's flushes, compactions and checkpoints and the version counts at its ends,
/// read from the engine's statistics; in `--ops` mode the window is the whole run, so they
/// equal the statistics' change around `run`. One client and no executor: the run is
/// deterministic. With the tiny LSM settings it flushes and compacts on the committers' path
/// but no checkpoint runs (no checkpoint task, no helper stalled at `l0_stop`): "not steady
/// (no checkpoint)", the test plan's case; with the standard settings at this size nothing is
/// flushed: "not steady (no checkpoint, no compaction)". A steady window is the unit test's
/// (`a_window_without_a_checkpoint_or_a_compaction_is_not_steady`): a checkpoint inside an
/// `--ops` window needs the checkpoint task, which items 1–8 and 13 bring.
#[test]
fn the_report_counts_the_window_s_maintenance() {
    let counts = |engine: &Engine, shop: &eshop::Eshop| {
        let st = engine.lsm_stats();
        (
            st.flushes,
            st.compactions,
            st.task_checkpoints + st.help_checkpoints,
            shop_versions(engine, shop),
        )
    };
    for tiny in [true, false] {
        let mut cfg = eshop::config(rizzdb_txn::EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..rizzdb_txn::EngineConfig::default()
        });
        if tiny {
            cfg.lsm = rizzdb_txn::LsmConfig::tiny();
        }
        let engine = Engine::create(Arc::new(rizzdb_log::SimVfs::new(23)), cfg).expect("create");
        let shop = eshop::setup(&engine, 1_000, 23);
        let opts = eshop::EshopOpts {
            products: 1_000,
            clients: 1,
            ops: Some(3_000),
            seed: 2,
            analytics: false,
            ..eshop::EshopOpts::default()
        };
        let before = counts(&engine, &shop);
        let report = eshop::run(&engine, &shop, &opts);
        let after = counts(&engine, &shop);
        let w = report.window;
        eprintln!("tiny {tiny}: {}", w.line());
        assert_eq!(
            (w.flushes, w.compactions, w.checkpoints),
            (after.0 - before.0, after.1 - before.1, after.2 - before.2),
            "tiny {tiny}"
        );
        assert_eq!(w.versions, [before.3, after.3], "tiny {tiny}");
        assert!(w.versions[1] > w.versions[0], "the run wrote: {w:?}");
        assert_eq!(report.seed, 2);
        let text = eshop::render(&report, std::time::Duration::ZERO);
        assert!(text.contains(&w.line()), "{text}");
        assert!(text.contains("seed: 2\n"), "{text}");
        if tiny {
            assert!(w.flushes > 0 && w.compactions > 0, "{w:?}");
            assert_eq!(w.checkpoints, 0, "{w:?}");
            assert!(
                text.contains("measuring window: not steady (no checkpoint); flushes "),
                "{text}"
            );
        } else {
            assert_eq!(
                (w.flushes, w.compactions, w.checkpoints),
                (0, 0, 0),
                "{w:?}"
            );
            assert!(
                text.contains("measuring window: not steady (no checkpoint, no compaction);"),
                "{text}"
            );
        }
    }
}
