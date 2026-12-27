//! Reproducible Probe A benchmark (`MS-0015`): 200k-product Full-Text Search & Facets suite
//! measuring build, cold open, rare/broad/multi-term/prefix/typo BM25 search, FTS + disjunctive
//! bitmap facets, and incremental document updates.

#![allow(clippy::cast_precision_loss)]

use std::path::Path;
use std::time::Instant;

use rizzdb::{Database, DatabaseConfig, StorageKind, Value};

/// Configuration for [`run_fts_probe`].
#[derive(Clone, Debug)]
pub struct FtsProbeOpts {
    /// Number of product rows to seed (Probe A default: 200,000).
    pub rows: usize,
    /// Number of timed repeats per query for warm p50 (Probe A default: 25).
    pub reps: usize,
    /// Number of documents updated in the incremental update test (default: 100).
    pub updates: usize,
}

impl Default for FtsProbeOpts {
    fn default() -> Self {
        Self {
            rows: 200_000,
            reps: 25,
            updates: 100,
        }
    }
}

/// Measured results of [`run_fts_probe`].
#[derive(Clone, Debug)]
pub struct FtsProbeReport {
    /// Total rows seeded into the `products` table.
    pub rows: usize,
    /// Distinct normalized FTS vocabulary terms.
    pub vocab_size: usize,
    /// On-disk size of persisted `.fts` file(s) in bytes.
    pub fts_disk_bytes: u64,
    /// Reported FTS heap memory footprint right after reopen in bytes.
    pub fts_memory_bytes: usize,
    /// Bulk row load wall-clock duration in milliseconds.
    pub load_ms: f64,
    /// Index build (`USING FULLTEXT` + `USING BITMAP`) duration in milliseconds.
    pub index_ms: f64,
    /// Cold `Database::open_with` duration in milliseconds.
    pub open_ms: f64,
    /// Warm p50 query latencies `(name, p50_ms, hits)`.
    pub queries: Vec<(&'static str, f64, u64)>,
    /// Total wall-clock duration for incremental text-column `UPDATE`s in milliseconds.
    pub update_total_ms: f64,
    /// Mean wall-clock duration per updated document in milliseconds.
    pub update_per_doc_ms: f64,
}

impl FtsProbeReport {
    /// Formats the report as a compact human-readable table.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        let _ = writeln!(
            s,
            "fts-probe: rows={} vocab={} fts_disk={:.2} MiB fts_mem={:.1} KiB",
            self.rows,
            self.vocab_size,
            self.fts_disk_bytes as f64 / (1024.0 * 1024.0),
            self.fts_memory_bytes as f64 / 1024.0,
        );
        let _ = writeln!(
            s,
            "  load={:.1} ms  index={:.1} ms  open_fresh={:.2} ms",
            self.load_ms, self.index_ms, self.open_ms,
        );
        for &(name, p50_ms, hits) in &self.queries {
            let _ = writeln!(s, "  {name:<26} p50={p50_ms:>7.3} ms  hits={hits}");
        }
        let _ = writeln!(
            s,
            "  fts_update_docs            total={:.2} ms  per_doc={:.3} ms/doc",
            self.update_total_ms, self.update_per_doc_ms,
        );
        s
    }

    /// Formats the report as one JSON object (`--json`): the timings and each query's p50.
    pub fn render_json(&self) -> String {
        let queries: Vec<serde_json::Value> = self
            .queries
            .iter()
            .map(|&(name, p50_ms, hits)| serde_json::json!({"name": name, "p50_ms": p50_ms, "hits": hits}))
            .collect();
        serde_json::json!({
            "rows": self.rows,
            "vocab": self.vocab_size,
            "fts_disk_bytes": self.fts_disk_bytes,
            "fts_memory_bytes": self.fts_memory_bytes,
            "load_ms": self.load_ms,
            "index_ms": self.index_ms,
            "open_ms": self.open_ms,
            "queries": queries,
            "update_per_doc_ms": self.update_per_doc_ms,
        })
        .to_string()
    }
}

fn median_ms(mut samples_ns: Vec<u128>) -> f64 {
    samples_ns.sort_unstable();
    let mid = samples_ns.len() / 2;
    samples_ns[mid] as f64 / 1_000_000.0
}

fn measure_p50<F: FnMut() -> u64>(reps: usize, mut f: F) -> (f64, u64) {
    // 3 warm-up iterations so caches reflect warm steady state.
    let mut last_hits = 0;
    for _ in 0..3 {
        last_hits = f();
    }
    let mut samples = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        last_hits = f();
        samples.push(t0.elapsed().as_nanos());
    }
    (median_ms(samples), last_hits)
}

/// Runs the Probe A FTS + Facets benchmark on `dir` (recreating it cleanly).
pub fn run_fts_probe(dir: &Path, opts: &FtsProbeOpts) -> FtsProbeReport {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create probe dir");

    let mut cfg = DatabaseConfig::embedded();
    cfg.storage = StorageKind::Column;
    let db = Database::create_with(dir, cfg.clone()).expect("create db");
    db.execute(
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            title TEXT NOT NULL,
            description TEXT NOT NULL,
            category_id BIGINT NOT NULL,
            brand TEXT NOT NULL,
            price_cents BIGINT NOT NULL,
            in_stock BOOL NOT NULL
        )",
    )
    .expect("create table");

    const BRANDS: [&str; 12] = [
        "NordTech", "Aether", "Kinetix", "Vertex", "Solstice", "Luminary", "Cobalt", "Stratos",
        "Hyperion", "Pulse", "Vanguard", "Orbis",
    ];
    const ADJ: [&str; 10] = [
        "Pro", "Ultra", "Studio", "Air", "Max", "Mini", "Core", "Prime", "Lite", "Apex",
    ];
    const NOUN: [&str; 10] = [
        "Laptop", "Keyboard", "Monitor", "Headset", "Router", "Mouse", "Speaker", "Dock", "Tablet",
        "Camera",
    ];
    const PRO_PREFIXES: [&str; 16] = [
        "processor",
        "projector",
        "protective",
        "product",
        "professional",
        "profile",
        "programmable",
        "prograde",
        "probook",
        "proseries",
        "proline",
        "protocol",
        "prototype",
        "prosound",
        "proview",
        "prolink",
    ];

    let t_load = Instant::now();
    let batch_size = 500;
    let mut id = 1usize;
    while id <= opts.rows {
        let end = (id + batch_size - 1).min(opts.rows);
        let mut sql = String::with_capacity(batch_size * 180);
        sql.push_str("INSERT INTO products VALUES ");
        for row_id in id..=end {
            if row_id > id {
                sql.push(',');
            }
            let brand = BRANDS[row_id % BRANDS.len()];
            let cat = (row_id % 8) + 1;
            let price = 4900 + ((row_id * 173) % 250_000);
            let in_stock = row_id % 5 != 0;
            let adj = if row_id % 9 == 0 {
                "Pro"
            } else {
                ADJ[row_id % ADJ.len()]
            };
            let noun = NOUN[(row_id / 3) % NOUN.len()];
            let model_bucket = row_id % 32_000;
            let extra_title = if row_id % 1000 == 0 {
                " raretoken"
            } else if row_id % 17 == 0 {
                " Ultrabook"
            } else {
                ""
            };
            let wireless = if row_id % 10 == 0 { "wireless " } else { "" };
            let gaming = if row_id % 19 == 0 { "gaming " } else { "" };
            let usb = if row_id % 7 == 0 { "usb " } else { "" };
            let mech = if row_id % 23 == 0 { "mechanical " } else { "" };
            let pro_ext = if row_id % 10 == 0 {
                PRO_PREFIXES[(row_id / 10) % PRO_PREFIXES.len()]
            } else {
                "standard"
            };
            use std::fmt::Write as _;
            let _ = write!(
                sql,
                "({row_id}, '{brand} {adj} {noun} m{model_bucket:05}{extra_title}', \
                 '{wireless}{gaming}{usb}{mech}{pro_ext} oled battery chassis v{}', \
                 {cat}, '{brand}', {price}, {in_stock})",
                row_id % 120
            );
        }
        db.execute(&sql).expect("insert batch");
        id = end + 1;
    }
    let load_ms = t_load.elapsed().as_secs_f64() * 1_000.0;

    let t_idx = Instant::now();
    db.execute("CREATE INDEX idx_products_fts ON products USING FULLTEXT (title, description)")
        .expect("create fts");
    let fts_disk_bytes: u64 = std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".seg") || name.ends_with(".fts")
        })
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .sum();
    db.execute(
        "CREATE INDEX idx_products_facets ON products USING BITMAP (category_id, brand, in_stock)",
    )
    .expect("create bitmap");
    let index_ms = t_idx.elapsed().as_secs_f64() * 1_000.0;
    db.checkpoint().expect("checkpoint after seed");
    db.close().expect("close after seed");

    let t_open = Instant::now();
    let db = Database::open_with(dir, cfg).expect("reopen db");
    let open_ms = t_open.elapsed().as_secs_f64() * 1_000.0;
    let stats = db.fts_stats("idx_products_fts").expect("fts stats");

    let mut queries = Vec::new();
    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "raretoken", 20)
            .expect("rare")
            .total_hits
    });
    queries.push(("fts_rare_single", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "pro", 20)
            .expect("broad")
            .total_hits
    });
    queries.push(("fts_broad_single", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "wireless gaming", 20)
            .expect("2term")
            .total_hits
    });
    queries.push(("fts_2term_and", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "usb laptop mechanical", 20)
            .expect("3term")
            .total_hits
    });
    queries.push(("fts_3term_and", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "wirel", 20)
            .expect("prefix")
            .total_hits
    });
    queries.push(("fts_prefix", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "ultrabok", 20)
            .expect("typo same first")
            .total_hits
    });
    queries.push(("fts_typo_same_first", p50, hits));

    let (p50, hits) = measure_p50(opts.reps, || {
        db.fts_search("idx_products_fts", "oltrabook", 20)
            .expect("typo diff first")
            .total_hits
    });
    queries.push(("fts_typo_diff_first", p50, hits));

    let sql_pure_cat = db
        .prepare("SELECT category_id, COUNT(*) AS cnt FROM products GROUP BY category_id")
        .expect("prepare pure cat");
    let sql_pure_brand = db
        .prepare("SELECT brand, COUNT(*) AS cnt FROM products WHERE category_id IN (1, 2) GROUP BY brand")
        .expect("prepare pure brand");
    let sql_pure_stock = db
        .prepare("SELECT in_stock, COUNT(*) AS cnt FROM products WHERE category_id IN (1, 2) GROUP BY in_stock")
        .expect("prepare pure stock");
    let (p50, hits) = measure_p50(opts.reps, || {
        let _ = sql_pure_cat.query(&[]).expect("pure cat");
        let brand_rows = sql_pure_brand.query(&[]).expect("pure brand");
        let _ = sql_pure_stock.query(&[]).expect("pure stock");
        (0..brand_rows.len())
            .map(|i| brand_rows.row(i).get_i64("cnt").expect("cnt").unwrap_or(0) as u64)
            .sum::<u64>()
    });
    queries.push(("pure_bitmap_facets", p50, hits));

    let sql_fts_cat = db
        .prepare(
            "SELECT category_id, COUNT(*) AS cnt FROM products WHERE fts_match($1) GROUP BY category_id",
        )
        .expect("prepare fts cat");
    let sql_fts_brand = db
        .prepare(
            "SELECT brand, COUNT(*) AS cnt FROM products WHERE category_id IN (1, 2) AND fts_match($1) GROUP BY brand",
        )
        .expect("prepare fts brand");
    let sql_fts_stock = db
        .prepare(
            "SELECT in_stock, COUNT(*) AS cnt FROM products WHERE category_id IN (1, 2) AND fts_match($1) GROUP BY in_stock",
        )
        .expect("prepare fts stock");
    let fts_facet_params = [Value::text("pro")];
    let (p50, hits) = measure_p50(opts.reps, || {
        let _ = sql_fts_cat.query(&fts_facet_params).expect("fts cat");
        let brand_rows = sql_fts_brand.query(&fts_facet_params).expect("fts brand");
        let _ = sql_fts_stock.query(&fts_facet_params).expect("fts stock");
        (0..brand_rows.len())
            .map(|i| brand_rows.row(i).get_i64("cnt").expect("cnt").unwrap_or(0) as u64)
            .sum::<u64>()
    });
    queries.push(("fts_plus_facets_counts", p50, hits));

    let sql_fts = db
        .prepare(
            "SELECT id, title, bm25() AS score FROM products \
             WHERE fts_match($1) ORDER BY bm25() DESC LIMIT 20",
        )
        .expect("prepare sql fts");
    let sql_params = [Value::text("pro")];
    let (p50, hits) = measure_p50(opts.reps, || {
        sql_fts.query(&sql_params).expect("sql fts topk").len() as u64
    });
    queries.push(("sql_fts_topk_bm25", p50, hits));

    let updates = opts.updates.max(1);
    let t_upd = Instant::now();
    let mut sess = db.connect();
    sess.begin().expect("begin update tx");
    for i in 1..=updates {
        let target_id = (i * 97) % opts.rows + 1;
        sess.execute(&format!(
            "UPDATE products SET title = 'Updated Quantum Device u{i:04}', \
             description = 'refreshed firmware wireless pro oled' WHERE id = {target_id}"
        ))
        .expect("update doc");
    }
    sess.commit().expect("commit update tx");
    let update_total_ms = t_upd.elapsed().as_secs_f64() * 1_000.0;
    let update_per_doc_ms = update_total_ms / updates as f64;

    db.close().expect("close final");

    FtsProbeReport {
        rows: opts.rows,
        vocab_size: stats.vocab_size,
        fts_disk_bytes,
        fts_memory_bytes: stats.memory_bytes,
        load_ms,
        index_ms,
        open_ms,
        queries,
        update_total_ms,
        update_per_doc_ms,
    }
}
