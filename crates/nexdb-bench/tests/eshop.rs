#![allow(clippy::disallowed_methods)] // a real directory and a CSV file, like the harness
//! Phase 18: the e-shop workload's smoke test (every operation runs, no lost stock update) and
//! the analytics queries against a client-side computation.

use std::sync::Arc;

use nexdb_bench::eshop;
use nexdb_core::Value;
use nexdb_txn::Engine;

fn engine() -> Engine {
    let vfs = Arc::new(nexdb_log::SimVfs::new(7));
    Engine::create(vfs, eshop::config(nexdb_txn::EngineConfig::default())).expect("create")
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
    // Phase 22 exit 5: checkout and price_stock need no emulation.
    assert!(
        eshop::EMULATIONS
            .iter()
            .all(|(op, _)| *op != "checkout" && *op != "price_stock"),
        "{:?}",
        eshop::EMULATIONS
    );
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
/// dirty set.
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
            // brand, category, color, size, material, price band
            [1, 2, 3, 4, 5, 7]
                .map(|c| match row.values()[c] {
                    Value::Int64(v) => v,
                    ref other => panic!("column {c}: {other:?}"),
                })
                .to_vec()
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
    let mut draws: Vec<eshop::FacetDraw> = (0..300)
        .map(|_| eshop::draw_facet(&shop, &mut rng))
        .collect();
    // Every selection at once, with and without the brand, on the largest categories.
    for category in 0..4 {
        for brand in [None, Some(0), Some(1)] {
            draws.push(eshop::FacetDraw {
                category,
                brand,
                colors: vec![3, 7],
                price_bands: vec![4, 5, 6],
                sizes: vec![2],
            });
        }
    }
    let (mut selected, mut nonempty) = (0, 0);
    for q in &draws {
        let got = eshop::facet_of(&engine, &shop, q);
        let (matched, counts) = oracle(q);
        assert_eq!((got.matched, &got.counts), (matched, &counts), "{q:?}");
        assert!(got.rows_fetched >= got.matched, "{q:?}");
        selected +=
            usize::from(!q.colors.is_empty() || !q.price_bands.is_empty() || !q.sizes.is_empty());
        nonempty += usize::from(got.matched > 0);
    }
    assert!(
        selected > 50 && nonempty > 50,
        "{selected} with selections, {nonempty} non-empty"
    );
    assert!(
        engine.index_dirty_inserts(shop.facet[5]).unwrap_or(0) > 0,
        "price changes dirtied the price-band index"
    );
}

#[test]
fn analytics_queries_match_a_client_side_computation() {
    let dir = std::env::temp_dir().join(format!("nexdb-eshop-analytics-{}", std::process::id()));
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
    let vfs = Arc::new(nexdb_log::StdVfs::new(&dir).expect("dir"));
    let engine =
        Engine::open(vfs, eshop::config(nexdb_txn::EngineConfig::default())).expect("open");
    let [q1, _, _] = eshop::analytics_queries(&engine, report.from_day);
    assert_eq!(q1, vec![(-1, i64::try_from(total).unwrap())]);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&csv);
    let _ = Value::Null;
}
