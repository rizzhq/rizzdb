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
