//! `rizzdb-bitmap-proto --dir D [--products 200000] [--probe-rows 200000] [--queries 200]
//!                      [--rounds 9] [--rewritten 25]`
//!
//! Two workloads, each answered by the engine's resident bitmap index and by the prototype's
//! pieces, the variants alternated within each round:
//!
//! - `eshop`: the e-shop benchmark's products and facet queries (`rizzdb-experiment eshop`'s
//!   `facet` operation: filters, selections, four counted positions), and as a filtered scan
//!   the candidate rows of each query's filters;
//! - `probe`: the `fts-probe` benchmark's products and its `pure_bitmap_facets` query.
//!
//! The pieces after the first rewrite `--rewritten` percent of the rows between them.
//! Variants: `engine`; `mem-N` (N pieces in memory); `signed-N` (a base piece and N-1 deltas
//! that name the rows they remove); `file-N` (N piece files, decoded bitmaps cached); `cold-N`
//! (the cache emptied before every query). One JSON line per workload and
//! variant with the µs per query of each round, then the maintenance costs. A variant whose
//! answer differs from the engine's fails the run.

// Measurement code: the wall clock and the caller's own files.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rand::SeedableRng as _;
use rand_chacha::ChaCha8Rng;
use rizzdb_bench::eshop::{self, position};
use rizzdb_bitmap_proto::{
    FacetAnswer, FacetQuery, FileStore, MemStore, Piece, Signed, build_pieces, candidates, facets,
    merge, piece_of_rows,
};
use rizzdb_core::{ColumnId, Value};
use rizzdb_txn::FacetSelect;

fn arg(name: &str, default: usize) -> usize {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map_or(default, |v| {
            v.parse().unwrap_or_else(|e| panic!("{name}: {e}"))
        })
}

fn str_arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Share of the rows that the pieces after the first rewrite, in total (`--rewritten PERCENT`).
fn rewritten() -> f64 {
    arg("--rewritten", 25) as f64 / 100.0
}

fn pieces_of(
    rows: &[(u64, Vec<i64>)],
    positions: usize,
    n: usize,
    mutable: &[(usize, i64)],
) -> Vec<Piece> {
    let share = if n > 1 {
        rewritten() / (n - 1) as f64
    } else {
        0.0
    };
    build_pieces(rows, positions, n, share, mutable)
}

/// One measured variant: answers query `i`, and resets what it must before a query.
struct Variant<'a> {
    name: String,
    answer: Box<dyn Fn(usize) -> FacetAnswer + 'a>,
    before: Box<dyn Fn() + 'a>,
}

/// Runs every variant over `queries` queries for `rounds` rounds (after one unmeasured round
/// that checks each answer against `variants[0]`'s) and prints a line per variant.
fn measure(workload: &str, variants: &[Variant<'_>], queries: usize, rounds: usize) {
    let truth: Vec<FacetAnswer> = (0..queries).map(|i| (variants[0].answer)(i)).collect();
    let mut times = vec![Vec::new(); variants.len()];
    for round in 0..=rounds {
        for k in 0..variants.len() {
            let k = (k + round) % variants.len();
            let v = &variants[k];
            let mut spent = std::time::Duration::ZERO;
            for (i, want) in truth.iter().enumerate() {
                (v.before)();
                let t = Instant::now();
                let got = (v.answer)(i);
                spent += t.elapsed();
                if round == 0 {
                    assert!(
                        got == *want,
                        "{workload}: {} differs on query {i}: {got:?} != {want:?}",
                        v.name
                    );
                }
            }
            if round > 0 {
                let us = spent.as_secs_f64() * 1e6 / queries as f64;
                times[k].push((us * 10.0).round() / 10.0);
            }
        }
    }
    for (v, t) in variants.iter().zip(&times) {
        println!(
            "{{\"workload\": \"{workload}\", \"variant\": \"{}\", \"us_per_query\": {t:?}}}",
            v.name
        );
    }
}

/// The variants of the prototype for `rows`, answering `query(i)` with `answer`.
fn proto_variants<'a>(
    dir: &Path,
    rows: &[(u64, Vec<i64>)],
    positions: usize,
    mutable: &[(usize, i64)],
    answer: impl Fn(&dyn Fn(&FacetQuery) -> FacetAnswer, usize) -> FacetAnswer + Copy + 'a,
) -> Vec<Variant<'a>> {
    let mut out = Vec::new();
    for n in [1, 2, 4, 8, 16, 32, 64] {
        let store = Arc::new(MemStore::new(pieces_of(rows, positions, n, mutable)));
        out.push(Variant {
            name: format!("mem-{n}"),
            answer: Box::new(move |i| answer(&|q| facets(&*store, q), i)),
            before: Box::new(|| {}),
        });
    }
    for n in [2, 4, 8, 16] {
        let store = Signed::new(&pieces_of(rows, positions, n, mutable));
        println!(
            "{{\"signed\": {n}, \"delta_rows\": {}}}",
            store.delta_rows()
        );
        out.push(Variant {
            name: format!("signed-{n}"),
            answer: Box::new(move |i| answer(&|q| facets(&store, q), i)),
            before: Box::new(|| {}),
        });
    }
    for n in [1, 4, 16] {
        let pieces = pieces_of(rows, positions, n, mutable);
        let store = Arc::new(
            FileStore::create(&dir.join(format!("pieces-{n}")), &pieces).expect("piece files"),
        );
        println!("{{\"files\": {n}, \"bytes\": {}}}", store.bytes);
        for cold in [false, true] {
            let (s1, s2) = (store.clone(), store.clone());
            out.push(Variant {
                name: format!("{}-{n}", if cold { "cold" } else { "file" }),
                answer: Box::new(move |i| answer(&|q| facets(&*s1, q), i)),
                before: Box::new(move || {
                    if cold {
                        s2.clear_cache();
                    }
                }),
            });
        }
    }
    out
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(x) => *x,
        Value::Bool(b) => i64::from(*b),
        Value::Decimal(d) => i64::try_from(d.units()).expect("a small decimal"),
        other => panic!("not an integer: {other:?}"),
    }
}

fn eshop_workload(dir: &Path, products: usize, queries: usize, rounds: usize) {
    let vfs = Arc::new(rizzdb_log::StdVfs::new(dir.join("eshop")).expect("dir"));
    let engine =
        rizzdb_txn::Engine::create(vfs, eshop::config(rizzdb_txn::EngineConfig::default()))
            .expect("create (the directory must be empty)");
    let shop = eshop::setup(&engine, i64::try_from(products).expect("products"), 1);
    engine.checkpoint().expect("checkpoint");

    // The table as the index sees it: brand, category, color, size, material, price band, stock band.
    let txn = engine.begin_read_only();
    let columns: Vec<ColumnId> = (1..=7).map(ColumnId::new).collect();
    let mut rows: Vec<(u64, Vec<i64>)> = Vec::with_capacity(products);
    for batch in
        rizzdb_query::Reader::table_columns(&txn, shop.products, &columns, &[]).expect("scan")
    {
        let batch = batch.expect("scan");
        for (i, id) in batch.row_ids.iter().enumerate() {
            let mut codes: Vec<i64> = batch.columns.iter().map(|c| int(&c.get(i))).collect();
            codes[5] = eshop::price_band(codes[5]);
            codes[6] = eshop::stock_band(codes[6]);
            rows.push((id.sequence, codes));
        }
    }
    drop(txn);
    println!("{{\"workload\": \"eshop\", \"rows\": {}}}", rows.len());

    let mut rng = ChaCha8Rng::seed_from_u64(7);
    let mut stock_rng = ChaCha8Rng::seed_from_u64(8);
    let draws: Vec<eshop::FacetDraw> = (0..queries)
        .map(|_| eshop::draw_facet(&shop, &mut rng, &mut stock_rng))
        .collect();
    let filters_of = |d: &eshop::FacetDraw| {
        let mut filters = vec![(1, d.category)];
        filters.extend(d.brand.map(|b| (0, b)));
        filters
    };
    let plans: Vec<FacetQuery> = draws
        .iter()
        .map(|d| {
            let mut selections = Vec::new();
            for (pos, codes) in [(2, &d.colors), (3, &d.sizes), (5, &d.price_bands)] {
                if !codes.is_empty() {
                    selections.push((pos, codes.clone()));
                }
            }
            if d.in_stock {
                selections.push((6, vec![1]));
            }
            FacetQuery {
                filters: filters_of(d),
                selections,
                counts: vec![2, 3, 4, 5],
            }
        })
        .collect();

    let mutable = [(5, 10), (6, 2)];
    let (engine_ref, shop_ref, draws_ref, plans_ref) = (&engine, &shop, &draws, &plans);
    let mut variants = vec![Variant {
        name: "engine".into(),
        answer: Box::new(move |i| {
            let r = eshop::facet_of(engine_ref, shop_ref, &draws_ref[i]);
            FacetAnswer {
                matched: r.matched as u64,
                counts: r
                    .counts
                    .iter()
                    .map(|c| c.iter().map(|(v, n)| (*v, *n as u64)).collect())
                    .collect(),
            }
        }),
        before: Box::new(|| {}),
    }];
    variants.extend(proto_variants(dir, &rows, 7, &mutable, move |run, i| {
        run(&plans_ref[i])
    }));
    measure("eshop facets", &variants, queries, rounds);
    drop(variants);

    // The filtered scan: the candidate rows of each query's filters (category, and brand in
    // half of them); fetching their rows is the same work in every design.
    let scan_engine = |i: usize| -> u64 {
        let d = &draws[i];
        let mut conds = vec![FacetSelect::new(
            shop.facet,
            position::CATEGORY,
            vec![Value::Int64(d.category)],
        )];
        conds.extend(
            d.brand
                .map(|b| FacetSelect::new(shop.facet, position::BRAND, vec![Value::Int64(b)])),
        );
        let txn = engine.begin_read_only();
        let scan = rizzdb_txn::BitmapScan {
            table: shop.products,
            conds,
        };
        txn.bitmap_scan(&scan, &[])
            .expect("bitmap scan")
            .row_ids
            .len() as u64
    };
    let filters: Vec<Vec<(usize, i64)>> = draws.iter().map(filters_of).collect();
    let filters = &filters;
    let as_answer = |n: u64| FacetAnswer {
        matched: n,
        counts: Vec::new(),
    };
    let mut variants = vec![Variant {
        name: "engine".into(),
        answer: Box::new(move |i| as_answer(scan_engine(i))),
        before: Box::new(|| {}),
    }];
    for n in [1, 4, 16, 64] {
        let store = MemStore::new(pieces_of(&rows, 7, n, &mutable));
        variants.push(Variant {
            name: format!("mem-{n}"),
            answer: Box::new(move |i| as_answer(candidates(&store, &filters[i], &[]).len())),
            before: Box::new(|| {}),
        });
    }
    for n in [2, 4, 16] {
        let store = Signed::new(&pieces_of(&rows, 7, n, &mutable));
        variants.push(Variant {
            name: format!("signed-{n}"),
            answer: Box::new(move |i| as_answer(candidates(&store, &filters[i], &[]).len())),
            before: Box::new(|| {}),
        });
    }
    measure("eshop filtered scan", &variants, queries, rounds);
    drop(variants);

    maintenance("eshop", &rows, 7, &mutable);
    engine.close().expect("close");
}

/// What keeping the pieces costs: building one from rows (an index inside a data run is rebuilt
/// from the run's rows at every compaction of that run) and merging pieces (a segment merge
/// reads bitmaps only).
fn maintenance(
    workload: &str,
    rows: &[(u64, Vec<i64>)],
    positions: usize,
    mutable: &[(usize, i64)],
) {
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let build = median(
        (0..5)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(piece_of_rows(positions, rows.iter().cloned()));
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect(),
    );
    println!(
        "{{\"workload\": \"{workload}\", \"build_from_rows_ms\": {build:.2}, \"rows\": {}}}",
        rows.len()
    );
    for n in [2, 4, 8, 16] {
        let pieces = pieces_of(rows, positions, n, mutable);
        let ms = median(
            (0..5)
                .map(|_| {
                    let t = Instant::now();
                    std::hint::black_box(merge(&pieces));
                    t.elapsed().as_secs_f64() * 1e3
                })
                .collect(),
        );
        assert!(
            merge(&pieces) == merge(&pieces_of(rows, positions, 1, mutable)),
            "a merge equals the table"
        );
        println!("{{\"workload\": \"{workload}\", \"merge_pieces\": {n}, \"merge_ms\": {ms:.2}}}");
    }
}

fn probe_workload(dir: &Path, rows_n: usize, rounds: usize) {
    const BRANDS: [&str; 12] = [
        "NordTech", "Aether", "Kinetix", "Vertex", "Solstice", "Luminary", "Cobalt", "Stratos",
        "Hyperion", "Pulse", "Vanguard", "Orbis",
    ];
    let mut cfg = rizzdb::DatabaseConfig::embedded();
    cfg.storage = rizzdb::StorageKind::Column;
    let db = rizzdb::Database::create_with(dir.join("probe"), cfg).expect("create db");
    db.execute(
        "CREATE TABLE products (id INT PRIMARY KEY, title TEXT NOT NULL, category_id INT NOT NULL, \
         brand TEXT NOT NULL, price_cents INT NOT NULL, in_stock BOOL NOT NULL)",
    )
    .expect("create table");
    // The rows of `rizzdb-experiment fts-probe` (its indexed columns; a short title).
    let mut sorted = BRANDS;
    sorted.sort_unstable();
    let mut rows = Vec::with_capacity(rows_n);
    let mut id = 1usize;
    while id <= rows_n {
        let end = (id + 499).min(rows_n);
        let mut sql = String::from("INSERT INTO products VALUES ");
        for r in id..=end {
            use std::fmt::Write as _;
            let (brand, cat, stock) = (BRANDS[r % BRANDS.len()], (r % 8) + 1, r % 5 != 0);
            let _ = write!(
                sql,
                "{}({r}, '{brand} m{:05}', {cat}, '{brand}', {}, {stock})",
                if r > id { "," } else { "" },
                r % 32_000,
                4900 + ((r * 173) % 250_000)
            );
            let code = sorted.iter().position(|b| *b == brand).expect("a brand") as i64;
            rows.push((r as u64, vec![cat as i64, code, i64::from(stock)]));
        }
        db.execute(&sql).expect("insert");
        id = end + 1;
    }
    db.execute(
        "CREATE INDEX idx_products_facets ON products USING BITMAP (category_id, brand, in_stock)",
    )
    .expect("create bitmap");
    assert!(
        db.wait_indexes_ready("products", std::time::Duration::from_secs(600))
            .expect("index")
    );
    db.checkpoint().expect("checkpoint");

    let query = rizzdb::FacetQuery::table("products")
        .select("category_id", vec![Value::Int64(1), Value::Int64(2)])
        .count("category_id")
        .count("brand")
        .count("in_stock");
    let plan = FacetQuery {
        filters: Vec::new(),
        selections: vec![(0, vec![1, 2])],
        counts: vec![0, 1, 2],
    };
    let (db_ref, query_ref, plan_ref) = (&db, &query, &plan);
    let code_of = move |v: &Value| match v {
        Value::Text(s) => sorted.iter().position(|b| **b == **s).expect("a brand") as i64,
        other => int(other),
    };
    let mut variants = vec![Variant {
        name: "engine".into(),
        answer: Box::new(move |_| {
            let (counts, path) = db_ref.facets(query_ref).expect("facets");
            assert_eq!(path, rizzdb_query::FacetPath::Bitmap, "the facet path");
            FacetAnswer {
                matched: counts.matched as u64,
                counts: counts
                    .columns
                    .iter()
                    .map(|c| c.iter().map(|(v, n)| (code_of(v), *n as u64)).collect())
                    .collect(),
            }
        }),
        before: Box::new(|| {}),
    }];
    let mutable = [(2, 2)];
    variants.extend(proto_variants(
        &dir.join("probe-pieces"),
        &rows,
        3,
        &mutable,
        move |run, _| run(plan_ref),
    ));
    measure("probe pure_bitmap_facets", &variants, 25, rounds);
    drop(variants);
    maintenance("probe", &rows, 3, &mutable);
    db.close().expect("close");
}

fn main() {
    let dir = str_arg("--dir").expect("--dir <empty directory>");
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir.join("eshop")).expect("dir");
    let rounds = arg("--rounds", 9);
    eshop_workload(
        dir,
        arg("--products", 200_000),
        arg("--queries", 200),
        rounds,
    );
    probe_workload(dir, arg("--probe-rows", 200_000), rounds);
}
