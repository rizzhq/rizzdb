//! Business logic, native roaring-bitmap disjunctive faceting, typeahead search,
//! transactional checkout, and cohort analytics for the demo e-shop.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for the UI SQL inspector

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use rizzdb::{
    DataType, Database, FacetPath, FacetQuery, Order, Result, Value, col, fts_tokenize, lit,
};
use rizzdb_events::{CohortQuery, EventExpr, EventStore};
use serde_json::json;

use crate::admin::{
    CursorMode, cursor_row_order, parse_featured_cursor, parse_i64_cursor, parse_i64_pair_cursor,
    parse_rank_cursor,
};
use crate::facets::{CATEGORY_SCHEMAS, COLORS, WARRANTIES, category_by_id, color_hex};
use crate::seed::{BRANDS, CATEGORIES};

/// A single timed database operation recorded for the UI's SQL/Engine Latency Inspector and OTel.
#[derive(Clone, Debug, Default)]
pub struct QueryTrace {
    /// SQL statement, native `FacetQuery`, or `EventStore` operation description.
    pub sql: String,
    /// Execution duration in milliseconds.
    pub ms: f64,
    /// Wall-clock start (Unix nanoseconds) for the OTel span; `0` = unknown.
    pub start_unix_ns: u64,
    /// Rows or items returned.
    pub rows: usize,
    /// Optional physical scan plan summary (e.g. `OrderedIndex idx_products_cat_rating ...`).
    pub plan: Option<String>,
    /// Optional rows fetched from storage during an index scan.
    pub rows_fetched: Option<usize>,
    /// Optional ordered-index entries requested from storage.
    pub ordered_entries_asked: Option<usize>,
    /// What the engine did for this operation (counters and exclusive phase times).
    pub profile: Option<rizzdb::profile::QueryProfile>,
}

impl QueryTrace {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut v = json!({
            "sql": self.sql,
            "ms": (self.ms * 1000.0).round() / 1000.0,
            "rows": self.rows,
        });
        if let Some(obj) = v.as_object_mut() {
            if self.start_unix_ns > 0 {
                // A string: the value exceeds the integer precision of JavaScript numbers.
                obj.insert(
                    "start_unix_ns".to_owned(),
                    serde_json::Value::String(self.start_unix_ns.to_string()),
                );
            }
            if let Some(plan) = &self.plan {
                obj.insert("plan".to_owned(), serde_json::Value::String(plan.clone()));
            }
            if let Some(f) = self.rows_fetched {
                obj.insert("rows_fetched".to_owned(), json!(f));
            }
            if let Some(a) = self.ordered_entries_asked {
                obj.insert("ordered_entries_asked".to_owned(), json!(a));
            }
            if let Some(p) = &self.profile {
                obj.insert("profile".to_owned(), profile_json(p));
            }
        }
        v
    }
}

/// A profile as JSON: `phases` (`[name, ms, calls]`, longest first, with the uncovered rest as
/// `other`) and the non-zero `counters`.
fn profile_json(p: &rizzdb::profile::QueryProfile) -> serde_json::Value {
    let ms = |nanos: u64| (nanos as f64 / 1_000.0).round() / 1_000.0;
    let mut phases: Vec<_> = p.phases().collect();
    phases.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut list: Vec<serde_json::Value> = phases
        .into_iter()
        .map(|(phase, nanos, calls)| json!([phase.name(), ms(nanos), calls]))
        .collect();
    list.push(json!(["other", ms(p.other_nanos()), 1]));
    let counters: serde_json::Map<String, serde_json::Value> = p
        .counters()
        .map(|(c, n)| (c.name().to_owned(), json!(n)))
        .collect();
    json!({ "phases": list, "counters": counters })
}

/// Multi-value disjunctive filter & pagination parameters for `GET /api/products`.
#[derive(Clone, Debug, Default)]
pub struct ProductFilter {
    /// Optional category ID (`1..=8`).
    pub category_id: Option<i64>,
    /// Multi-select brand names (OR within brand).
    pub brands: Vec<String>,
    /// Multi-select finish/color names (OR within color).
    pub colors: Vec<String>,
    /// Multi-select warranty durations in months (OR within warranty).
    pub warranties: Vec<i64>,
    /// Optional in-stock filter.
    pub in_stock: Option<bool>,
    /// Optional minimum rating in tenths (e.g. `45` = `4.5★ & up`).
    pub min_rating_tenths: Option<i64>,
    /// Optional minimum price in cents.
    pub min_price_cents: Option<i64>,
    /// Optional maximum price in cents.
    pub max_price_cents: Option<i64>,
    /// Multi-select category text attributes in `products.specs` (OR within each facet).
    pub attr_s: [Vec<String>; 6],
    /// Optional numeric range lower bounds for category numeric specs in `products.specs`.
    pub attr_n_min: [Option<i64>; 2],
    /// Optional numeric range upper bounds for category numeric specs in `products.specs`.
    pub attr_n_max: [Option<i64>; 2],
    /// Optional boolean feature toggles for category boolean specs in `products.specs`.
    pub attr_b: [Option<bool>; 3],
    /// Optional case-insensitive multi-token search over full-text indexed columns (including `specs`).
    pub q: Option<String>,
    /// Sort mode: `"featured"`, `"price"`, `"-price"`, `"rating"`, `"-rating"`, `"id"`, `"-id"`.
    pub sort: String,
    /// Optional forward keyset cursor (`?after=`).
    pub after: Option<String>,
    /// Optional backward keyset cursor (`?before=`).
    pub before: Option<String>,
    /// Page size (`1..=100`).
    pub limit: usize,
}

/// Shared application state for the demo e-shop.
pub struct ShopApp {
    pub(crate) db: Arc<Database>,
    pub(crate) events: Arc<EventStore>,
    otel: Arc<rizzdb_otel::OtelStore>,
    next_order_id: AtomicI64,
    next_item_id: AtomicI64,
    pub(crate) next_shipment_id: AtomicI64,
    pub(crate) next_event_id: AtomicI64,
    pub(crate) next_movement_id: AtomicI64,
    pub(crate) next_review_id: AtomicI64,
    pub(crate) next_cart_item_id: AtomicI64,
    pub(crate) next_prod_event_id: AtomicI64,
    pub(crate) current_week: i64,
}

impl ShopApp {
    /// Wraps an opened & seeded [`Database`] + [`EventStore`] using default [`rizzdb_otel::OtelConfig`].
    ///
    /// The `idx_products_fts` full-text index is managed and persisted by RizzDB itself
    /// (`CREATE INDEX ... USING FULLTEXT`), so startup requires zero table scans.
    pub fn new(db: Database, events: Arc<EventStore>) -> Result<Self> {
        Self::new_with_otel_config(db, events, rizzdb_otel::OtelConfig::default())
    }

    /// Wraps an opened & seeded [`Database`] + [`EventStore`] with explicit [`rizzdb_otel::OtelConfig`]
    /// (for example supplying `data_dir` and `open_ms` for disk and instance health reporting).
    pub fn new_with_otel_config(
        db: Database,
        events: Arc<EventStore>,
        otel_cfg: rizzdb_otel::OtelConfig,
    ) -> Result<Self> {
        crate::seed::ensure_extended_seed(&db)?;
        let db = Arc::new(db);
        let otel = Arc::new(rizzdb_otel::OtelStore::new(Arc::clone(&db), otel_cfg)?);
        let max_id = |tbl: &str| -> Result<i64> {
            Ok(db
                .query(&format!("SELECT MAX(id) AS m FROM {tbl}"))?
                .row(0)
                .get_i64("m")?
                .unwrap_or(0))
        };
        let max_order = max_id("orders")?;
        let max_item = max_id("order_items")?;
        let max_shipment = max_id("shipments")?;
        let max_event = max_id("order_events")?;
        let max_movement = max_id("inventory_movements")?;
        let max_review = max_id("reviews")?;
        let max_cart = max_id("cart_items")?;
        let max_prod_event = max_id("product_events")?;

        Ok(Self {
            db,
            events,
            otel,
            next_order_id: AtomicI64::new(max_order + 1),
            next_item_id: AtomicI64::new(max_item + 1),
            next_shipment_id: AtomicI64::new(max_shipment + 1),
            next_event_id: AtomicI64::new(max_event + 1),
            next_movement_id: AtomicI64::new(max_movement + 1),
            next_review_id: AtomicI64::new(max_review + 1),
            next_cart_item_id: AtomicI64::new(max_cart + 1),
            next_prod_event_id: AtomicI64::new(max_prod_event + 1),
            current_week: 11,
        })
    }

    /// Embedded OpenTelemetry observability store sharing this database.
    pub fn otel_store(&self) -> &Arc<rizzdb_otel::OtelStore> {
        &self.otel
    }

    /// Current unified engine & query-memory metrics snapshot.
    pub fn db_metrics(&self) -> rizzdb::DatabaseMetrics {
        self.db.metrics()
    }

    /// Consumes `self` and cleanly closes the underlying database.
    pub fn close(self) -> Result<()> {
        let _ = self.events.flush();
        drop(self.otel);
        drop(self.events);
        match Arc::try_unwrap(self.db) {
            Ok(db) => db.close(),
            Err(_) => Ok(()),
        }
    }

    /// Health and high-level table counts.
    pub fn health(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let products = self.timed_count("SELECT COUNT(*) AS c FROM products", &mut traces)?;
        let orders = self.timed_count("SELECT COUNT(*) AS c FROM orders", &mut traces)?;
        let users = self.timed_count("SELECT COUNT(*) AS c FROM users", &mut traces)?;
        let event_marks = self.timed_count("SELECT SUM(card) AS c FROM events", &mut traces)?;
        let fts_stats = self.db.fts_stats("idx_products_fts").unwrap_or_default();
        Ok(json!({
            "ok": true,
            "stats": {
                "products": products,
                "orders": orders,
                "users": users,
                "event_marks": event_marks,
                "cached_event_buckets": self.events.cached_buckets(),
                "fts_docs": fts_stats.doc_count,
                "fts_vocab": fts_stats.vocab_size,
                "fts_memory_kb": fts_stats.memory_bytes / 1024,
            },
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Returns all category schemas (17 facets each), color swatches, brands, and live counts.
    pub fn categories(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let fq = FacetQuery::table("products").count("category_id");
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.facets(&fq));
        let (fc, path) = res?;
        traces.push(QueryTrace {
            sql: format!("FACETS products [{path:?}] count(category_id)"),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: fc.columns.first().map_or(0, Vec::len),
            plan: Some(format!("FacetPath::{path:?}")),
            ..Default::default()
        });

        let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
        if let Some(col_counts) = fc.columns.first() {
            for (val, cnt) in col_counts {
                if let Value::Int64(id) = val {
                    counts.insert(*id, *cnt);
                }
            }
        }

        let categories: Vec<serde_json::Value> = CATEGORY_SCHEMAS
            .iter()
            .map(|c| {
                let mut v = c.to_json();
                if let Some(obj) = v.as_object_mut() {
                    obj.insert(
                        "product_count".to_owned(),
                        json!(counts.get(&c.id).copied().unwrap_or(0)),
                    );
                }
                v
            })
            .collect();

        let colors: Vec<serde_json::Value> = COLORS
            .iter()
            .map(|c| json!({"name": c.name, "hex": c.hex}))
            .collect();

        Ok(json!({
            "total_products": fc.matched,
            "categories": categories,
            "brands": BRANDS,
            "colors": colors,
            "warranties": WARRANTIES,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Live grouped typeahead / autocomplete (`GET /api/suggest?q=...&category=...`).
    ///
    /// When `raw_q` is empty (zero-state on search focus), serves popular searches from
    /// `product_events`, live category counts, and top-rated in-stock products directly from
    /// RizzDB without hard-coded suggestions.
    pub fn suggest(&self, raw_q: &str, category_id: Option<i64>) -> Result<serde_json::Value> {
        const SUGGEST_COLUMNS: &[&str] = &[
            "id",
            "sku",
            "name",
            "category_id",
            "brand",
            "color",
            "price_cents",
            "in_stock",
            "rating_tenths",
        ];

        let mut traces = Vec::new();
        let tokens = fts_tokenize(raw_q, false);
        if tokens.is_empty() {
            // Zero-state suggestions sourced 100% from RizzDB:
            // 1. Recent popular searches from `product_events`.
            let t_ev = Instant::now();
            let ev_sql = "SELECT id, detail_json FROM product_events \
                          WHERE event_type = 'search' ORDER BY id DESC LIMIT 200";
            let (ev_res, ev_prof) = rizzdb::profile::capture(|| self.db.query_with_stats(ev_sql));
            let mut popular_searches: Vec<serde_json::Value> = Vec::new();
            if let Ok((ev_rs, ev_stats)) = ev_res {
                let mut counts: std::collections::BTreeMap<String, i64> =
                    std::collections::BTreeMap::new();
                for row in ev_rs.iter() {
                    if let Ok(Some(raw)) = row.get_str("detail_json")
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
                        && let Some(q) = v.get("query").and_then(serde_json::Value::as_str)
                    {
                        let trimmed = q.trim();
                        if !trimmed.is_empty() {
                            *counts.entry(trimmed.to_owned()).or_insert(0) += 1;
                        }
                    }
                }
                let mut sorted: Vec<(String, i64)> = counts.into_iter().collect();
                sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                sorted.truncate(5);
                for (q, cnt) in sorted {
                    popular_searches.push(json!({"query": q, "count": cnt}));
                }
                traces.push(QueryTrace {
                    sql: ev_sql.to_owned(),
                    ms: t_ev.elapsed().as_secs_f64() * 1_000.0,
                    start_unix_ns: crate::otel::unix_ns_at(t_ev),
                    profile: Some(ev_prof),
                    rows: ev_rs.len(),
                    plan: Some(ev_stats.plan),
                    rows_fetched: Some(ev_stats.rows_fetched),
                    ordered_entries_asked: Some(ev_stats.ordered_entries_asked),
                });
            }

            // 2. Live category product counts from bitmap facet index.
            let t_cat = Instant::now();
            let cat_fq = FacetQuery::table("products").count("category_id");
            let (cat_res, cat_prof) = rizzdb::profile::capture(|| self.db.facets(&cat_fq));
            let (cat_fc, cat_path) = cat_res?;
            traces.push(QueryTrace {
                sql: format!("FACETS products [{cat_path:?}] count(category_id) (zero-state)"),
                ms: t_cat.elapsed().as_secs_f64() * 1_000.0,
                start_unix_ns: crate::otel::unix_ns_at(t_cat),
                profile: Some(cat_prof),
                rows: CATEGORY_SCHEMAS.len(),
                plan: Some(format!("FacetPath::{cat_path:?}")),
                ..Default::default()
            });
            let mut cat_counts: BTreeMap<i64, usize> = BTreeMap::new();
            if let Some(vals) = cat_fc.columns.first() {
                for (v, cnt) in vals {
                    if let Value::Int64(id) = v {
                        cat_counts.insert(*id, *cnt);
                    }
                }
            }
            let categories: Vec<serde_json::Value> = CATEGORY_SCHEMAS
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "slug": c.slug,
                        "name": c.name,
                        "tagline": c.tagline,
                        "icon": c.icon,
                        "product_count": cat_counts.get(&c.id).copied().unwrap_or(0),
                    })
                })
                .collect();

            // 3. Top-rated in-stock products directly from RizzDB via facet_rows.
            let t_top = Instant::now();
            let top_fq = FacetQuery::table("products").select("in_stock", vec![Value::Bool(true)]);
            let (top_res, top_prof) = rizzdb::profile::capture(|| {
                self.db.facet_rows(
                    &top_fq,
                    SUGGEST_COLUMNS,
                    &[("rating_tenths", Order::Desc), ("id", Order::Asc)],
                    0,
                    4,
                )
            });
            let (_, top_rows) = top_res?;
            traces.push(QueryTrace {
                sql: "FACET ROWS products WHERE in_stock = true ORDER BY rating_tenths DESC, id ASC LIMIT 4".to_owned(),
                ms: t_top.elapsed().as_secs_f64() * 1_000.0,
                start_unix_ns: crate::otel::unix_ns_at(t_top),
                profile: Some(top_prof),
                rows: top_rows.len(),
                plan: Some("FacetRows (top-rated in-stock)".to_owned()),
                rows_fetched: Some(top_rows.len()),
                ..Default::default()
            });
            let mut products = Vec::with_capacity(top_rows.len());
            for row in top_rows.iter() {
                let cid = row.get_i64("category_id")?.unwrap_or(0);
                let cname = category_by_id(cid).map_or("Other", |c| c.name);
                let color = row.get_str("color")?.unwrap_or("Obsidian Black");
                products.push(json!({
                    "id": row.get_i64("id")?,
                    "sku": row.get_str("sku")?,
                    "name": row.get_str("name")?,
                    "category_id": cid,
                    "category_name": cname,
                    "brand": row.get_str("brand")?,
                    "color": color,
                    "color_hex": color_hex(color),
                    "price_cents": row.get_i64("price_cents")?,
                    "in_stock": row.get_bool("in_stock")?,
                    "rating_tenths": row.get_i64("rating_tenths")?,
                }));
            }

            return Ok(json!({
                "query": raw_q,
                "zero_state": true,
                "popular_searches": popular_searches,
                "categories": categories,
                "brands": [],
                "specs": [],
                "products": products,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        let norm_matches = |hay: &str| -> bool {
            let hay_toks = fts_tokenize(hay, true);
            tokens
                .iter()
                .all(|qt| hay_toks.iter().any(|ht| ht.starts_with(qt.as_str())))
        };
        let norm_matches_any = |hay: &str| -> bool {
            let hay_toks = fts_tokenize(hay, true);
            tokens
                .iter()
                .any(|qt| hay_toks.iter().any(|ht| ht.starts_with(qt.as_str())))
        };

        // 1. Matching categories (by name, slug, tagline, or noun).
        let mut cat_matches = Vec::new();
        for c in CATEGORY_SCHEMAS {
            let hay = format!(
                "{} {} {} {} {}",
                c.name,
                c.slug,
                c.tagline,
                c.nouns.join(" "),
                c.tags.join(" ")
            );
            if norm_matches(&hay) {
                cat_matches.push(json!({
                    "id": c.id,
                    "slug": c.slug,
                    "name": c.name,
                    "tagline": c.tagline,
                    "icon": c.icon,
                }));
            }
        }

        // 2. Matching brands.
        let mut brand_matches = Vec::new();
        for &b in BRANDS {
            if norm_matches(b) {
                brand_matches.push(json!({"brand": b}));
            }
        }

        // 3. Matching category-specific attribute values: require at least one query token
        //    to directly match the spec label or value (not solely the category name), while
        //    still allowing combined queries like "oled laptop" or "64gb laptop".
        let mut spec_matches = Vec::new();
        for c in CATEGORY_SCHEMAS {
            if let Some(cid) = category_id
                && c.id != cid
            {
                continue;
            }
            for tf in &c.text_facets {
                for &val in tf.values {
                    let direct_hay = format!("{} {}", tf.label, val);
                    let full_hay = format!("{direct_hay} {}", c.name);
                    if norm_matches_any(&direct_hay) && norm_matches(&full_hay) {
                        spec_matches.push(json!({
                            "category_id": c.id,
                            "category_name": c.name,
                            "facet_key": tf.key,
                            "facet_label": tf.label,
                            "value": val,
                        }));
                        if spec_matches.len() >= 6 {
                            break;
                        }
                    }
                }
                if spec_matches.len() >= 6 {
                    break;
                }
            }
            if spec_matches.len() >= 6 {
                break;
            }
        }

        // 4. Top 6 products by full text (global across all categories unless explicitly scoped).
        let rows = if let Some(cid) = category_id {
            let fq = FacetQuery::table("products")
                .select("category_id", vec![Value::Int64(cid)])
                .matching("idx_products_fts", raw_q);
            let t0 = Instant::now();
            let (res, profile) =
                rizzdb::profile::capture(|| self.db.facet_rows(&fq, SUGGEST_COLUMNS, &[], 0, 6));
            let (total, rs) = res?;
            traces.push(QueryTrace {
                sql: format!(
                    "FACET ROWS products WHERE category_id = {cid} MATCHING idx_products_fts \"{}\" LIMIT 6 -> {total} hits",
                    raw_q.trim()
                ),
                ms: t0.elapsed().as_secs_f64() * 1_000.0,
                start_unix_ns: crate::otel::unix_ns_at(t0),
                profile: Some(profile),
                rows: rs.len(),
                plan: Some("FacetRows (category bitmap ∩ FTS match)".to_owned()),
                rows_fetched: Some(rs.len()),
                ..Default::default()
            });
            rs
        } else {
            let t_fts = Instant::now();
            let (res, profile) =
                rizzdb::profile::capture(|| self.db.fts_search("idx_products_fts", raw_q, 6));
            let fts_res = res?;
            let fts_ms = t_fts.elapsed().as_secs_f64() * 1_000.0;
            let typo_tag = if fts_res.used_typo_fallback {
                ", typo-tolerant"
            } else {
                ""
            };
            traces.push(QueryTrace {
                sql: format!(
                    "FTS INDEX idx_products_fts [Roaring+BM25{typo_tag}] \"{}\" -> {} hits",
                    raw_q.trim(),
                    fts_res.total_hits
                ),
                ms: fts_ms,
                start_unix_ns: crate::otel::unix_ns_at(t_fts),
                profile: Some(profile),
                rows: fts_res.rows.len(),
                plan: Some("FtsIndex idx_products_fts".to_owned()),
                rows_fetched: Some(fts_res.rows.len()),
                ..Default::default()
            });
            fts_res.rows
        };

        let mut products = Vec::new();
        for row in rows.iter() {
            let cid = row.get_i64("category_id")?.unwrap_or(0);
            let cname = category_by_id(cid).map_or("Other", |c| c.name);
            let color = row.get_str("color")?.unwrap_or("Obsidian Black");
            products.push(json!({
                "id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "category_id": cid,
                "category_name": cname,
                "brand": row.get_str("brand")?,
                "color": color,
                "color_hex": color_hex(color),
                "price_cents": row.get_i64("price_cents")?,
                "in_stock": row.get_bool("in_stock")?,
                "rating_tenths": row.get_i64("rating_tenths")?,
            }));
            if products.len() >= 6 {
                break;
            }
        }

        Ok(json!({
            "query": raw_q,
            "categories": cat_matches,
            "brands": brand_matches,
            "specs": spec_matches,
            "products": products,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Faceted catalog search, true disjunctive facet counts, sorting, and keyset cursor
    /// pagination (no `OFFSET`).
    #[allow(clippy::too_many_lines)]
    pub fn list_products(&self, f: &ProductFilter) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let limit = f.limit.clamp(1, 100);
        let fetch_lim = limit + 1;
        let after = f.after.as_deref();
        let before = f.before.as_deref();

        let raw_q = f.q.as_deref().unwrap_or("").trim();
        let tokens = fts_tokenize(raw_q, false);

        // 0. If free-text query is present, resolve via native roaring-bitmap FtsIndex +
        //    `Database::facet_rows_after` (or bounded BM25 rank cursor for default relevance).
        if !tokens.is_empty() {
            return self.list_products_fts(f, raw_q, limit, &mut traces);
        }

        // 1. Compute true disjunctive facet counts + total matched products via native [Bitmap].
        let (total, facet_path_label, facets_json) =
            self.compute_facets_native(f, None, &mut traces)?;
        if total == 0 {
            return Ok(json!({
                "total": 0,
                "limit": limit,
                "has_more": false,
                "has_prev": false,
                "next_cursor": serde_json::Value::Null,
                "prev_cursor": serde_json::Value::Null,
                "facet_path": facet_path_label,
                "items": [],
                "facets": facets_json,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        // 2. Keyset-paginated products (no OFFSET):
        //    - Without JSON spec filters: SQL `ORDER BY ... LIMIT (limit + 1)` with composite
        //      keyset OR bounds pushed into ordered indexes / PK.
        //    - With JSON spec filters: `Database::facet_rows_after` intersecting
        //      `idx_products_facets ∩ idx_products_specs` with O(limit) ordered/PK/bucket seeks.
        let use_json_facet_rows = has_spec_filters(f);
        let (raw_items, is_after, is_before) = match f.sort.as_str() {
            "price" | "-price" => {
                let base_asc = f.sort == "price";
                let cursor = parse_i64_pair_cursor(after, before);
                let (query_asc, extra_sql, after_vals) = match cursor {
                    CursorMode::First => (base_asc, None, Vec::new()),
                    CursorMode::After((p, id)) => {
                        let op = if base_asc { ">" } else { "<" };
                        (
                            base_asc,
                            Some(format!(
                                "(price_cents {op} {p} OR (price_cents = {p} AND id {op} {id}))"
                            )),
                            vec![Value::Int64(p), Value::Int64(id)],
                        )
                    }
                    CursorMode::Before((p, id)) => {
                        let op = if base_asc { "<" } else { ">" };
                        (
                            !base_asc,
                            Some(format!(
                                "(price_cents {op} {p} OR (price_cents = {p} AND id {op} {id}))"
                            )),
                            vec![Value::Int64(p), Value::Int64(id)],
                        )
                    }
                };
                let (order_sql, order_slice): (&str, &[(&str, Order)]) = if query_asc {
                    (
                        "price_cents ASC, id ASC",
                        &[("price_cents", Order::Asc), ("id", Order::Asc)],
                    )
                } else {
                    (
                        "price_cents DESC, id DESC",
                        &[("price_cents", Order::Desc), ("id", Order::Desc)],
                    )
                };
                let rows = self.fetch_product_slice(
                    f,
                    use_json_facet_rows,
                    order_sql,
                    order_slice,
                    extra_sql.as_deref(),
                    &after_vals,
                    fetch_lim,
                    &mut traces,
                )?;
                (rows, cursor.is_after(), cursor.is_before())
            }
            "rating" | "-rating" => {
                let base_asc = f.sort == "rating";
                let cursor = parse_i64_pair_cursor(after, before);
                let (query_asc, extra_sql, after_vals) = match cursor {
                    CursorMode::First => (base_asc, None, Vec::new()),
                    CursorMode::After((r, id)) => {
                        let op = if base_asc { ">" } else { "<" };
                        (
                            base_asc,
                            Some(format!(
                                "(rating_tenths {op} {r} OR (rating_tenths = {r} AND id {op} {id}))"
                            )),
                            vec![Value::Int64(r), Value::Int64(id)],
                        )
                    }
                    CursorMode::Before((r, id)) => {
                        let op = if base_asc { "<" } else { ">" };
                        (
                            !base_asc,
                            Some(format!(
                                "(rating_tenths {op} {r} OR (rating_tenths = {r} AND id {op} {id}))"
                            )),
                            vec![Value::Int64(r), Value::Int64(id)],
                        )
                    }
                };
                let (order_sql, order_slice): (&str, &[(&str, Order)]) = if query_asc {
                    (
                        "rating_tenths ASC, id ASC",
                        &[("rating_tenths", Order::Asc), ("id", Order::Asc)],
                    )
                } else {
                    (
                        "rating_tenths DESC, id DESC",
                        &[("rating_tenths", Order::Desc), ("id", Order::Desc)],
                    )
                };
                let rows = self.fetch_product_slice(
                    f,
                    use_json_facet_rows,
                    order_sql,
                    order_slice,
                    extra_sql.as_deref(),
                    &after_vals,
                    fetch_lim,
                    &mut traces,
                )?;
                (rows, cursor.is_after(), cursor.is_before())
            }
            "id" | "-id" => {
                let base_asc = f.sort == "id";
                let cursor = parse_i64_cursor(after, before);
                let (query_asc, extra_sql, after_vals) = match cursor {
                    CursorMode::First => (base_asc, None, Vec::new()),
                    CursorMode::After(id) => {
                        let op = if base_asc { ">" } else { "<" };
                        (
                            base_asc,
                            Some(format!("id {op} {id}")),
                            vec![Value::Int64(id)],
                        )
                    }
                    CursorMode::Before(id) => {
                        let op = if base_asc { "<" } else { ">" };
                        (
                            !base_asc,
                            Some(format!("id {op} {id}")),
                            vec![Value::Int64(id)],
                        )
                    }
                };
                let (order_sql, order_slice): (&str, &[(&str, Order)]) = if query_asc {
                    ("id ASC", &[("id", Order::Asc)])
                } else {
                    ("id DESC", &[("id", Order::Desc)])
                };
                let rows = self.fetch_product_slice(
                    f,
                    use_json_facet_rows,
                    order_sql,
                    order_slice,
                    extra_sql.as_deref(),
                    &after_vals,
                    fetch_lim,
                    &mut traces,
                )?;
                (rows, cursor.is_after(), cursor.is_before())
            }
            _ => {
                // "Featured" (default): in-stock first, then out-of-stock, each ordered by
                // `rating_tenths DESC, id DESC` (reversed for `before`).
                let cursor = parse_featured_cursor(after, before);
                let mut rows = Vec::with_capacity(fetch_lim);
                let run_part = |stock_val: bool,
                                query_asc: bool,
                                keyset: Option<(i64, i64)>,
                                part_lim: usize,
                                traces: &mut Vec<QueryTrace>|
                 -> Result<Vec<serde_json::Value>> {
                    let mut g = f.clone();
                    g.in_stock = Some(stock_val);
                    let (order_sql, order_slice): (&str, &[(&str, Order)]) = if query_asc {
                        (
                            "rating_tenths ASC, id ASC",
                            &[("rating_tenths", Order::Asc), ("id", Order::Asc)],
                        )
                    } else {
                        (
                            "rating_tenths DESC, id DESC",
                            &[("rating_tenths", Order::Desc), ("id", Order::Desc)],
                        )
                    };
                    let (extra_sql, after_vals) = match keyset {
                        Some((r, id)) => {
                            let op = if query_asc { ">" } else { "<" };
                            (
                                Some(format!(
                                    "(rating_tenths {op} {r} OR (rating_tenths = {r} AND id {op} {id}))"
                                )),
                                vec![Value::Int64(r), Value::Int64(id)],
                            )
                        }
                        None => (None, Vec::new()),
                    };
                    self.fetch_product_slice(
                        &g,
                        use_json_facet_rows,
                        order_sql,
                        order_slice,
                        extra_sql.as_deref(),
                        &after_vals,
                        part_lim,
                        traces,
                    )
                };
                match cursor {
                    CursorMode::First => {
                        if f.in_stock != Some(false) {
                            rows.extend(run_part(true, false, None, fetch_lim, &mut traces)?);
                        }
                        if f.in_stock != Some(true) && rows.len() < fetch_lim {
                            rows.extend(run_part(
                                false,
                                false,
                                None,
                                fetch_lim - rows.len(),
                                &mut traces,
                            )?);
                        }
                    }
                    CursorMode::After((cur_stock, cur_r, cur_id)) => {
                        if cur_stock {
                            if f.in_stock != Some(false) {
                                rows.extend(run_part(
                                    true,
                                    false,
                                    Some((cur_r, cur_id)),
                                    fetch_lim,
                                    &mut traces,
                                )?);
                            }
                            if f.in_stock != Some(true) && rows.len() < fetch_lim {
                                rows.extend(run_part(
                                    false,
                                    false,
                                    None,
                                    fetch_lim - rows.len(),
                                    &mut traces,
                                )?);
                            }
                        } else if f.in_stock != Some(true) {
                            rows.extend(run_part(
                                false,
                                false,
                                Some((cur_r, cur_id)),
                                fetch_lim,
                                &mut traces,
                            )?);
                        }
                    }
                    CursorMode::Before((cur_stock, cur_r, cur_id)) => {
                        if !cur_stock {
                            if f.in_stock != Some(true) {
                                rows.extend(run_part(
                                    false,
                                    true,
                                    Some((cur_r, cur_id)),
                                    fetch_lim,
                                    &mut traces,
                                )?);
                            }
                            if f.in_stock != Some(false) && rows.len() < fetch_lim {
                                rows.extend(run_part(
                                    true,
                                    true,
                                    None,
                                    fetch_lim - rows.len(),
                                    &mut traces,
                                )?);
                            }
                        } else if f.in_stock != Some(false) {
                            rows.extend(run_part(
                                true,
                                true,
                                Some((cur_r, cur_id)),
                                fetch_lim,
                                &mut traces,
                            )?);
                        }
                    }
                }
                (rows, cursor.is_after(), cursor.is_before())
            }
        };

        let (row_indices, has_more, has_prev) =
            cursor_row_order(raw_items.len(), limit, total, is_after, is_before);
        let items: Vec<serde_json::Value> = row_indices
            .into_iter()
            .map(|i| raw_items[i].clone())
            .collect();
        let next_cursor = if has_more {
            items.last().map(|it| format_product_cursor(&f.sort, it))
        } else {
            None
        };
        let prev_cursor = if has_prev {
            items.first().map(|it| format_product_cursor(&f.sort, it))
        } else {
            None
        };

        Ok(json!({
            "total": total,
            "limit": limit,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "facet_path": facet_path_label,
            "items": items,
            "facets": facets_json,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_product_slice(
        &self,
        part_filter: &ProductFilter,
        use_json_facet_rows: bool,
        order_by_sql: &str,
        order_by_slice: &[(&str, Order)],
        extra_sql_cond: Option<&str>,
        after_vals: &[Value],
        part_limit: usize,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<Vec<serde_json::Value>> {
        if part_limit == 0 {
            return Ok(Vec::new());
        }
        let mut items = Vec::with_capacity(part_limit);
        if use_json_facet_rows {
            let part_fq = product_facet_query(part_filter, None);
            let t0 = Instant::now();
            let (res, profile) = rizzdb::profile::capture(|| {
                self.db.facet_rows_after(
                    &part_fq,
                    PRODUCT_COLUMNS,
                    order_by_slice,
                    after_vals,
                    part_limit,
                )
            });
            let after_note = if after_vals.is_empty() {
                ""
            } else {
                " AFTER cursor"
            };
            let trace_sql = format!(
                "FACET ROWS products (specs JSON bitmap) ORDER BY {order_by_sql}{after_note} LIMIT {part_limit}"
            );
            let ms = t0.elapsed().as_secs_f64() * 1_000.0;
            let start_unix_ns = crate::otel::unix_ns_at(t0);
            let (_, rs) = match res {
                Ok(ok) => ok,
                Err(e) => {
                    crate::otel::push_request_trace(
                        QueryTrace {
                            sql: trace_sql,
                            ms,
                            start_unix_ns,
                            profile: Some(profile),
                            plan: Some(format!("ERROR: {e}")),
                            ..Default::default()
                        }
                        .to_json(),
                    );
                    return Err(e);
                }
            };
            let trace = QueryTrace {
                sql: trace_sql,
                ms,
                start_unix_ns,
                profile: Some(profile),
                rows: rs.len(),
                plan: Some("FacetRows (idx_products_facets ∩ idx_products_specs)".to_owned()),
                rows_fetched: Some(rs.len()),
                ..Default::default()
            };
            crate::otel::push_request_trace(trace.to_json());
            traces.push(trace);
            for row in rs.iter() {
                items.push(product_row_to_json(row)?);
            }
        } else {
            let mut conds = build_product_where_conds(part_filter);
            if let Some(extra) = extra_sql_cond {
                conds.push(extra.to_owned());
            }
            let where_part = if conds.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", conds.join(" AND "))
            };
            let list_sql = format!(
                "SELECT id, sku, name, category_id, brand, color, warranty_months, \
                        price_cents, stock, in_stock, rating_tenths, specs \
                 FROM products{where_part} ORDER BY {order_by_sql} LIMIT {part_limit}"
            );
            let t0 = Instant::now();
            let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(&list_sql));
            let ms = t0.elapsed().as_secs_f64() * 1_000.0;
            let start_unix_ns = crate::otel::unix_ns_at(t0);
            let (rs, stats) = match res {
                Ok(ok) => ok,
                Err(e) => {
                    crate::otel::push_request_trace(
                        QueryTrace {
                            sql: list_sql,
                            ms,
                            start_unix_ns,
                            profile: Some(profile),
                            plan: Some(format!("ERROR: {e}")),
                            ..Default::default()
                        }
                        .to_json(),
                    );
                    return Err(e);
                }
            };
            let trace = QueryTrace {
                sql: list_sql,
                ms,
                start_unix_ns,
                profile: Some(profile),
                rows: rs.len(),
                plan: Some(stats.plan),
                rows_fetched: Some(stats.rows_fetched),
                ordered_entries_asked: Some(stats.ordered_entries_asked),
            };
            crate::otel::push_request_trace(trace.to_json());
            traces.push(trace);
            for row in rs.iter() {
                items.push(product_row_to_json(row)?);
            }
        }
        Ok(items)
    }

    /// Native RizzDB roaring-bitmap disjunctive faceting (`Database::facets`).
    fn compute_facets_native(
        &self,
        f: &ProductFilter,
        text: Option<&str>,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<(usize, &'static str, serde_json::Value)> {
        let mut fq = product_facet_query(f, text);

        // Counted columns: shared scalar columns (omit category_id when already scoped to one
        // category, since filters do not carry across categories) + 9 JSON spec paths when in a category.
        let count_categories = f.category_id.is_none();
        if count_categories {
            fq = fq.count("category_id");
        }
        fq = fq
            .count("brand")
            .count("color")
            .count("warranty_months")
            .count("in_stock")
            .count("rating_tenths");
        if let Some(schema) = f.category_id.and_then(category_by_id) {
            for tf in &schema.text_facets {
                fq = fq.count_json("specs", tf.path);
            }
            for bf in &schema.bool_facets {
                fq = fq.count_json("specs", bf.path);
            }
        }

        let num_counted = fq.counts.len() + fq.json_counts.len();
        let num_sel = fq.selections.len() + fq.json_selections.len() + fq.json_ranges.len();
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.facets(&fq));
        let (fc, path) = res?;
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let path_label = match path {
            FacetPath::Bitmap => "Bitmap",
            FacetPath::Fetch => "Fetch",
            FacetPath::Scan => "Scan",
        };
        traces.push(QueryTrace {
            sql: match text {
                Some(t) => format!(
                    "FACETS products [{path_label}] MATCHING idx_products_fts \"{}\" disjunctive({num_counted} facets, {num_sel} active selections)",
                    t.trim()
                ),
                None => format!(
                    "FACETS products [{path_label}] disjunctive({num_counted} facets, {num_sel} active selections)"
                ),
            },
            ms,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: fc.matched,
            plan: Some(format!("FacetPath::{path_label}")),
            ..Default::default()
        });

        let facets_json = format_facet_counts(
            &fc.columns,
            &fc.json_columns,
            f.category_id,
            count_categories,
        );
        Ok((fc.matched, path_label, facets_json))
    }

    /// Full-text search as a facet query: the engine restricts the bitmap facet request to the
    /// `FULLTEXT` match (`FacetQuery::matching`), so the counts and the total are exact, and
    /// paginates matches with keyset cursors (`Database::facet_rows_after` for explicit sorts;
    /// bounded BM25 rank cursor `r_{idx}` for default relevance).
    #[allow(clippy::too_many_lines)]
    fn list_products_fts(
        &self,
        f: &ProductFilter,
        raw_q: &str,
        limit: usize,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<serde_json::Value> {
        let (total, facet_path_label, facets_json) =
            self.compute_facets_native(f, Some(raw_q), traces)?;
        let facet_path = format!("FTS+{facet_path_label}");
        if total == 0 {
            return Ok(json!({
                "total": 0,
                "limit": limit,
                "has_more": false,
                "has_prev": false,
                "next_cursor": serde_json::Value::Null,
                "prev_cursor": serde_json::Value::Null,
                "facet_path": facet_path,
                "items": [],
                "facets": facets_json,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        let after = f.after.as_deref();
        let before = f.before.as_deref();
        let fq = product_facet_query(f, Some(raw_q));
        let explicit_sort = matches!(
            f.sort.as_str(),
            "price" | "-price" | "rating" | "-rating" | "id" | "-id"
        );

        if !explicit_sort {
            // Default BM25 relevance order: bounded rank cursor (`r_{idx}`).
            let (start, end) = match parse_rank_cursor(after, before) {
                CursorMode::First => (0, limit.min(total)),
                CursorMode::After(idx) => {
                    let s = idx.saturating_add(1).min(total);
                    (s, (s + limit).min(total))
                }
                CursorMode::Before(idx) => {
                    let e = idx.min(total);
                    (e.saturating_sub(limit), e)
                }
            };
            let take = end.saturating_sub(start);
            let mut items = Vec::with_capacity(take);
            if take > 0 {
                let t0 = Instant::now();
                let (res, profile) = rizzdb::profile::capture(|| {
                    self.db.facet_rows(&fq, PRODUCT_COLUMNS, &[], start, take)
                });
                let (_, rows) = res?;
                let trace = QueryTrace {
                    sql: format!(
                        "FACET ROWS products MATCHING idx_products_fts \"{}\" ORDER BY BM25 LIMIT {take} FROM r_{start}",
                        raw_q.trim()
                    ),
                    ms: t0.elapsed().as_secs_f64() * 1_000.0,
                    start_unix_ns: crate::otel::unix_ns_at(t0),
                    profile: Some(profile),
                    rows: rows.len(),
                    plan: Some("FacetRows (bitmap candidates ∩ FTS match)".to_owned()),
                    ..Default::default()
                };
                crate::otel::push_request_trace(trace.to_json());
                traces.push(trace);
                for row in rows.iter() {
                    items.push(product_row_to_json(row)?);
                }
            }
            let actual_end = start + items.len();
            let has_more = actual_end < total && !items.is_empty();
            let has_prev = start > 0 && !items.is_empty();
            let next_cursor = has_more.then(|| format!("r_{}", actual_end - 1));
            let prev_cursor = has_prev.then(|| format!("r_{start}"));
            return Ok(json!({
                "total": total,
                "limit": limit,
                "has_more": has_more,
                "has_prev": has_prev,
                "next_cursor": next_cursor,
                "prev_cursor": prev_cursor,
                "facet_path": facet_path,
                "items": items,
                "facets": facets_json,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        // Explicit sort over FTS matches: O(limit) keyset seek via `Database::facet_rows_after`.
        let fetch_lim = limit + 1;
        let (order_by, after_vals, is_after, is_before): (
            &[(&str, Order)],
            Vec<Value>,
            bool,
            bool,
        ) = match f.sort.as_str() {
            "price" | "-price" => {
                let base_asc = f.sort == "price";
                let cursor = parse_i64_pair_cursor(after, before);
                let (query_asc, vals) = match cursor {
                    CursorMode::First => (base_asc, Vec::new()),
                    CursorMode::After((p, id)) => {
                        (base_asc, vec![Value::Int64(p), Value::Int64(id)])
                    }
                    CursorMode::Before((p, id)) => {
                        (!base_asc, vec![Value::Int64(p), Value::Int64(id)])
                    }
                };
                let ord: &[(&str, Order)] = if query_asc {
                    &[("price_cents", Order::Asc), ("id", Order::Asc)]
                } else {
                    &[("price_cents", Order::Desc), ("id", Order::Desc)]
                };
                (ord, vals, cursor.is_after(), cursor.is_before())
            }
            "rating" | "-rating" => {
                let base_asc = f.sort == "rating";
                let cursor = parse_i64_pair_cursor(after, before);
                let (query_asc, vals) = match cursor {
                    CursorMode::First => (base_asc, Vec::new()),
                    CursorMode::After((r, id)) => {
                        (base_asc, vec![Value::Int64(r), Value::Int64(id)])
                    }
                    CursorMode::Before((r, id)) => {
                        (!base_asc, vec![Value::Int64(r), Value::Int64(id)])
                    }
                };
                let ord: &[(&str, Order)] = if query_asc {
                    &[("rating_tenths", Order::Asc), ("id", Order::Asc)]
                } else {
                    &[("rating_tenths", Order::Desc), ("id", Order::Desc)]
                };
                (ord, vals, cursor.is_after(), cursor.is_before())
            }
            _ => {
                // "id" | "-id"
                let base_asc = f.sort == "id";
                let cursor = parse_i64_cursor(after, before);
                let (query_asc, vals) = match cursor {
                    CursorMode::First => (base_asc, Vec::new()),
                    CursorMode::After(id) => (base_asc, vec![Value::Int64(id)]),
                    CursorMode::Before(id) => (!base_asc, vec![Value::Int64(id)]),
                };
                let ord: &[(&str, Order)] = if query_asc {
                    &[("id", Order::Asc)]
                } else {
                    &[("id", Order::Desc)]
                };
                (ord, vals, cursor.is_after(), cursor.is_before())
            }
        };

        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| {
            self.db
                .facet_rows_after(&fq, PRODUCT_COLUMNS, order_by, &after_vals, fetch_lim)
        });
        let (_, rows) = res?;
        let sort = order_by
            .iter()
            .map(|(c, o)| format!("{c} {}", if *o == Order::Desc { "DESC" } else { "ASC" }))
            .collect::<Vec<_>>()
            .join(", ");
        let after_note = if after_vals.is_empty() {
            ""
        } else {
            " AFTER cursor"
        };
        let trace = QueryTrace {
            sql: format!(
                "FACET ROWS products MATCHING idx_products_fts \"{}\" ORDER BY {sort}{after_note} LIMIT {fetch_lim}",
                raw_q.trim()
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: rows.len(),
            plan: Some("FacetRows (bitmap candidates ∩ FTS match)".to_owned()),
            ..Default::default()
        };
        crate::otel::push_request_trace(trace.to_json());
        traces.push(trace);

        let (row_indices, has_more, has_prev) =
            cursor_row_order(rows.len(), limit, total, is_after, is_before);
        let mut items = Vec::with_capacity(row_indices.len());
        for idx in row_indices {
            items.push(product_row_to_json(rows.row(idx))?);
        }
        let next_cursor = if has_more {
            items.last().map(|it| format_product_cursor(&f.sort, it))
        } else {
            None
        };
        let prev_cursor = if has_prev {
            items.first().map(|it| format_product_cursor(&f.sort, it))
        } else {
            None
        };

        Ok(json!({
            "total": total,
            "limit": limit,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "facet_path": facet_path,
            "items": items,
            "facets": facets_json,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Fetches a single product by PK with full decoded specs and records a `view` event.
    pub fn get_product(&self, product_id: i64, user_id: u64) -> Result<Option<serde_json::Value>> {
        let mut traces = Vec::new();
        let sql = format!(
            "SELECT id, sku, name, category_id, brand, color, warranty_months, \
                    price_cents, stock, in_stock, rating_tenths, specs \
             FROM products WHERE id = {product_id}"
        );
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(&sql));
        let (rs, stats) = res?;
        traces.push(QueryTrace {
            sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        if rs.is_empty() {
            return Ok(None);
        }
        let product = product_row_to_json(rs.row(0))?;

        let te = Instant::now();
        let _ = self.events.mark("view", self.current_week, user_id)?;
        traces.push(QueryTrace {
            sql: format!(
                "EventStore::mark('view', week={}, user_id={user_id})",
                self.current_week
            ),
            ms: te.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(te),
            rows: 1,
            ..Default::default()
        });

        Ok(Some(json!({
            "product": product,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    /// Records a `cart` event in [`EventStore`].
    pub fn record_cart_event(&self, user_id: u64) -> Result<serde_json::Value> {
        let t0 = Instant::now();
        let added = self.events.mark("cart", self.current_week, user_id)?;
        let trace = QueryTrace {
            sql: format!(
                "EventStore::mark('cart', week={}, user_id={user_id})",
                self.current_week
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: usize::from(added),
            ..Default::default()
        };
        Ok(json!({
            "ok": true,
            "added": added,
            "queries": [trace.to_json()],
        }))
    }

    /// Transactional multi-table checkout: verifies stock, decrements `products.stock`, inserts
    /// `orders` + `order_items`, commits atomically, and records `purchase` in [`EventStore`].
    pub fn checkout(
        &self,
        user_id: i64,
        items: &[(i64, i64)],
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if items.is_empty() {
            return Ok(Err("cart is empty".to_owned()));
        }
        let mut traces = Vec::new();
        let t_tx = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;

        let mut line_details: Vec<(i64, i64, i64, i64, i64)> = Vec::with_capacity(items.len());
        let mut total_cents = 0i64;

        for &(product_id, qty) in items {
            if qty <= 0 {
                let _ = conn.rollback();
                return Ok(Err(format!(
                    "invalid quantity {qty} for product {product_id}"
                )));
            }
            let sel = format!(
                "SELECT id, category_id, price_cents, stock FROM products WHERE id = {product_id}"
            );
            let rs = conn.query(&sel)?;
            if rs.is_empty() {
                let _ = conn.rollback();
                return Ok(Err(format!("product {product_id} not found")));
            }
            let r = rs.row(0);
            let stock = r.get_i64("stock")?.unwrap_or(0);
            let price = r.get_i64("price_cents")?.unwrap_or(0);
            let cat_id = r.get_i64("category_id")?.unwrap_or(0);
            if stock < qty {
                let _ = conn.rollback();
                return Ok(Err(format!(
                    "insufficient stock for product {product_id}: requested {qty}, available {stock}"
                )));
            }
            let new_stock = stock - qty;
            total_cents += price * qty;
            line_details.push((product_id, cat_id, qty, price, new_stock));
        }

        let order_id = self.next_order_id.fetch_add(1, Ordering::Relaxed);
        let now_ms = (crate::otel::now_unix_ns() / 1_000_000) as i64;
        let upd = self
            .db
            .prepare("UPDATE products SET stock = $1, in_stock = $2 WHERE id = $3")?;
        let ins_order = self
            .db
            .prepare("INSERT INTO orders VALUES ($1, $2, $3, $4, $5, $6)")?;
        let ins_item = self
            .db
            .prepare("INSERT INTO order_items VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
        let ins_mov = self
            .db
            .prepare("INSERT INTO inventory_movements VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
        let ins_ev = self
            .db
            .prepare("INSERT INTO order_events VALUES ($1, $2, $3, $4, $5, $6, $7)")?;

        for &(product_id, cat_id, qty, price, new_stock) in &line_details {
            conn.execute_prepared(
                &upd,
                &[
                    Value::Int64(new_stock),
                    Value::Bool(new_stock > 0),
                    Value::Int64(product_id),
                ],
            )?;
            let item_id = self.next_item_id.fetch_add(1, Ordering::Relaxed);
            conn.execute_prepared(
                &ins_item,
                &[
                    Value::Int64(item_id),
                    Value::Int64(order_id),
                    Value::Int64(product_id),
                    Value::Int64(cat_id),
                    Value::Int64(qty),
                    Value::Int64(price),
                    Value::Int64(price * qty),
                ],
            )?;
            let mov_id = self.next_movement_id.fetch_add(1, Ordering::Relaxed);
            let wh_id = (product_id % crate::seed::WAREHOUSES.len() as i64) + 1;
            conn.execute_prepared(
                &ins_mov,
                &[
                    Value::Int64(mov_id),
                    Value::Int64(product_id),
                    Value::Int64(wh_id),
                    Value::Int64(-qty),
                    Value::text("order_checkout"),
                    Value::Int64(order_id),
                    Value::Int64(now_ms),
                ],
            )?;
        }

        conn.execute_prepared(
            &ins_order,
            &[
                Value::Int64(order_id),
                Value::Int64(user_id),
                Value::text("paid"),
                Value::Int64(total_cents),
                Value::Int64(self.current_week),
                Value::Int64(now_ms),
            ],
        )?;
        let ev_id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        conn.execute_prepared(
            &ins_ev,
            &[
                Value::Int64(ev_id),
                Value::Int64(order_id),
                Value::text("pending"),
                Value::text("paid"),
                Value::text(&format!("customer:{user_id}")),
                Value::text("Order placed and payment captured"),
                Value::Int64(now_ms),
            ],
        )?;
        let del_cart = self
            .db
            .prepare("DELETE FROM cart_items WHERE user_id = $1")?;
        conn.execute_prepared(&del_cart, &[Value::Int64(user_id)])?;
        conn.commit()?;

        traces.push(QueryTrace {
            sql: format!(
                "BEGIN; UPDATE products (stock) x{}; INSERT orders ({order_id}) + order_items; COMMIT",
                line_details.len()
            ),
            ms: t_tx.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t_tx),
            rows: line_details.len() + 1,
            ..Default::default()
        });

        let te = Instant::now();
        let uid = u64::try_from(user_id.max(1)).unwrap_or(1);
        // Best-effort post-commit analytics: never fail an already-committed order.
        let _ = self.events.mark("purchase", self.current_week, uid);
        let _ = self.events.flush();
        let first_pid = line_details.first().map_or(0, |x| x.0);
        let first_cat = line_details.first().map_or(0, |x| x.1);
        let _ = self.track_product_event(
            &format!("user_{user_id}"),
            user_id,
            "purchase",
            "/api/checkout",
            first_cat,
            first_pid,
            order_id,
            &json!({
                "total_cents": total_cents,
                "item_count": line_details.len(),
            })
            .to_string(),
        );
        traces.push(QueryTrace {
            sql: format!(
                "EventStore::mark('purchase', week={}, user_id={uid}) + flush()",
                self.current_week
            ),
            ms: te.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(te),
            rows: 1,
            ..Default::default()
        });

        Ok(Ok(json!({
            "order_id": order_id,
            "user_id": user_id,
            "status": "paid",
            "total_cents": total_cents,
            "item_count": line_details.len(),
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    /// Combined SQL OLAP + `rizzdb-events` funnel & `12×8` retention cohort dashboard.
    pub fn analytics(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();

        // 1. Order KPIs by status.
        let status_sql = "SELECT status, COUNT(*) AS cnt, SUM(total_cents) AS rev FROM orders GROUP BY status ORDER BY rev DESC";
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(status_sql));
        let (status_rs, stats) = res?;
        traces.push(QueryTrace {
            sql: status_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: status_rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        let mut by_status = Vec::new();
        let mut total_orders = 0i64;
        let mut gross_revenue_cents = 0i64;
        for row in status_rs.iter() {
            let st = row.get_str("status")?.unwrap_or("");
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            let rev = row.get_i64("rev")?.unwrap_or(0);
            total_orders += cnt;
            if st != "cancelled" {
                gross_revenue_cents += rev;
            }
            by_status.push(json!({"status": st, "orders": cnt, "revenue_cents": rev}));
        }

        // 2. Revenue & units sold by category (JOIN + GROUP BY).
        let cat_sql = "SELECT c.name AS category, SUM(oi.qty) AS units, \
                       SUM(oi.line_total_cents) AS revenue_cents \
                       FROM order_items oi \
                       JOIN categories c ON c.id = oi.category_id \
                       GROUP BY c.name \
                       ORDER BY revenue_cents DESC";
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(cat_sql));
        let (cat_rs, stats) = res?;
        traces.push(QueryTrace {
            sql: cat_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: cat_rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        let mut by_category = Vec::new();
        for row in cat_rs.iter() {
            by_category.push(json!({
                "category": row.get_str("category")?.unwrap_or(""),
                "units": row.get_i64("units")?.unwrap_or(0),
                "revenue_cents": row.get_i64("revenue_cents")?.unwrap_or(0),
            }));
        }

        // 3. Top 10 best-selling products (aggregate first in CTE, then join 10 rows).
        let top_sql = "WITH top AS ( \
                           SELECT product_id, SUM(qty) AS units, SUM(line_total_cents) AS revenue_cents \
                           FROM order_items \
                           GROUP BY product_id \
                           ORDER BY revenue_cents DESC \
                           LIMIT 10 \
                       ) \
                       SELECT p.id, p.name, p.brand, t.units, t.revenue_cents \
                       FROM top t \
                       JOIN products p ON p.id = t.product_id \
                       ORDER BY t.revenue_cents DESC";
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(top_sql));
        let (top_rs, stats) = res?;
        traces.push(QueryTrace {
            sql: top_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            profile: Some(profile),
            rows: top_rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        let mut top_products = Vec::new();
        for row in top_rs.iter() {
            top_products.push(json!({
                "id": row.get_i64("id")?,
                "name": row.get_str("name")?,
                "brand": row.get_str("brand")?,
                "units": row.get_i64("units")?.unwrap_or(0),
                "revenue_cents": row.get_i64("revenue_cents")?.unwrap_or(0),
            }));
        }

        // 4. Live behavioral conversion funnel via roaring EventStore.
        let tf = Instant::now();
        let e_signup = EventExpr::any_bucket("signup", 0..12);
        let e_view = EventExpr::any_bucket("view", 0..20);
        let e_cart = EventExpr::any_bucket("cart", 0..20);
        let e_purchase = EventExpr::any_bucket("purchase", 0..20);
        let c_signup = self.events.count(&e_signup)?;
        let c_view = self.events.count(&e_signup.clone().and(e_view.clone()))?;
        let c_cart = self.events.count(&e_signup.clone().and(e_cart.clone()))?;
        let c_purchase = self.events.count(&e_signup.and(e_purchase))?;
        traces.push(QueryTrace {
            sql: "EventStore::funnel(signup -> view -> cart -> purchase, weeks 0..20)".to_owned(),
            ms: tf.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(tf),
            rows: 4,
            ..Default::default()
        });

        // 5. Live 12x8 retention cohort matrix via roaring EventStore.
        let tc = Instant::now();
        let cohort_tbl = self.events.cohort(&CohortQuery {
            base_event: "signup".to_owned(),
            target_event: "view".to_owned(),
            start_bucket: 0,
            num_cohorts: 12,
            window: 8,
        })?;
        traces.push(QueryTrace {
            sql: "EventStore::cohort(base='signup', target='view', 12x8)".to_owned(),
            ms: tc.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(tc),
            rows: cohort_tbl.rows.len(),
            ..Default::default()
        });
        let cohort_rows: Vec<serde_json::Value> = cohort_tbl
            .rows
            .iter()
            .map(|r| {
                let pcts: Vec<f64> = (0..r.retained.len())
                    .map(|k| (r.retention_pct(k) * 10.0).round() / 10.0)
                    .collect();
                json!({
                    "bucket": r.bucket,
                    "base_count": r.base_count,
                    "retained": r.retained,
                    "pct": pcts,
                })
            })
            .collect();

        Ok(json!({
            "kpis": {
                "total_orders": total_orders,
                "gross_revenue_cents": gross_revenue_cents,
                "by_status": by_status,
            },
            "by_category": by_category,
            "top_products": top_products,
            "funnel": [
                {"stage": "Signup", "users": c_signup},
                {"stage": "Product View", "users": c_view},
                {"stage": "Add to Cart", "users": c_cart},
                {"stage": "Purchase", "users": c_purchase},
            ],
            "cohort": {
                "base_event": cohort_tbl.base_event,
                "target_event": cohort_tbl.target_event,
                "rows": cohort_rows,
            },
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Safe read-only SQL playground (`SELECT` / `WITH` / `EXPLAIN` only) with a 5-second timeout.
    pub fn run_readonly_sql(
        &self,
        sql: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        const MAX_SQL_BYTES: usize = 16_384;
        const SQL_PLAYGROUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(Err("empty SQL query".to_owned()));
        }
        if trimmed.len() > MAX_SQL_BYTES {
            return Ok(Err(format!(
                "SQL query exceeds maximum length ({MAX_SQL_BYTES} bytes)"
            )));
        }
        let first_word = trimmed
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if !matches!(first_word.as_str(), "SELECT" | "WITH" | "EXPLAIN") {
            return Ok(Err(
                "only read-only SELECT, WITH, or EXPLAIN queries are permitted in the playground"
                    .to_owned(),
            ));
        }

        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| {
            self.db
                .execute_with_timeout(trimmed, Some(SQL_PLAYGROUND_TIMEOUT))
        });
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let res = match res {
            Ok(ok) => ok,
            Err(e) => {
                crate::otel::push_request_trace(
                    QueryTrace {
                        sql: trimmed.to_owned(),
                        ms,
                        start_unix_ns: crate::otel::unix_ns_at(t0),
                        profile: Some(profile),
                        plan: Some(format!("ERROR: {e}")),
                        ..Default::default()
                    }
                    .to_json(),
                );
                return Err(e);
            }
        };
        match res {
            rizzdb::SqlResult::Query(rs) => {
                let cols: Vec<String> = rs.columns().iter().map(|(n, _)| n.clone()).collect();
                let total_rows = rs.row_count();
                // Only the shown rows become values (not the whole result).
                let mut capped: Vec<Vec<serde_json::Value>> = Vec::new();
                'batches: for b in rs.batches() {
                    for r in 0..b.len() {
                        if capped.len() == 200 {
                            break 'batches;
                        }
                        capped.push(
                            b.columns()
                                .iter()
                                .map(|c| value_to_json(&c.get(r)))
                                .collect(),
                        );
                    }
                }
                let trace = QueryTrace {
                    sql: trimmed.to_owned(),
                    ms,
                    start_unix_ns: crate::otel::unix_ns_at(t0),
                    profile: Some(profile),
                    rows: total_rows,
                    ..Default::default()
                };
                Ok(Ok(json!({
                    "columns": cols,
                    "rows": capped,
                    "total_rows": total_rows,
                    "truncated": total_rows > 200,
                    "queries": [trace.to_json()],
                })))
            }
            rizzdb::SqlResult::Explain(plan) => {
                let trace = QueryTrace {
                    sql: trimmed.to_owned(),
                    ms,
                    start_unix_ns: crate::otel::unix_ns_at(t0),
                    profile: Some(profile),
                    rows: 1,
                    ..Default::default()
                };
                Ok(Ok(json!({
                    "columns": ["QUERY PLAN"],
                    "rows": [[plan]],
                    "total_rows": 1,
                    "truncated": false,
                    "queries": [trace.to_json()],
                })))
            }
            other => Ok(Err(format!("unexpected non-query result: {other:?}"))),
        }
    }

    fn timed_count(&self, sql: &str, traces: &mut Vec<QueryTrace>) -> Result<i64> {
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query(sql));
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let start_unix_ns = crate::otel::unix_ns_at(t0);
        let rs = match res {
            Ok(ok) => ok,
            Err(e) => {
                crate::otel::push_request_trace(
                    QueryTrace {
                        sql: sql.to_owned(),
                        ms,
                        start_unix_ns,
                        profile: Some(profile),
                        plan: Some(format!("ERROR: {e}")),
                        ..Default::default()
                    }
                    .to_json(),
                );
                return Err(e);
            }
        };
        let val = rs.row(0).get_i64("c")?.unwrap_or(0);
        let trace = QueryTrace {
            sql: sql.to_owned(),
            ms,
            start_unix_ns,
            profile: Some(profile),
            rows: 1,
            ..Default::default()
        };
        crate::otel::push_request_trace(trace.to_json());
        traces.push(trace);
        Ok(val)
    }
}

fn has_spec_filters(f: &ProductFilter) -> bool {
    f.category_id.is_some()
        && (f.attr_s.iter().any(|v| !v.is_empty())
            || f.attr_n_min.iter().any(Option::is_some)
            || f.attr_n_max.iter().any(Option::is_some)
            || f.attr_b.iter().any(Option::is_some))
}

fn format_facet_counts(
    columns: &[Vec<(Value, usize)>],
    json_columns: &[Vec<(Value, usize)>],
    category_id: Option<i64>,
    count_categories: bool,
) -> serde_json::Value {
    let base = usize::from(count_categories);

    // Optional 0: category_id (only counted when browsing All products)
    let cat_facets: Option<Vec<serde_json::Value>> = if count_categories {
        let mut cat_map: BTreeMap<i64, usize> = BTreeMap::new();
        if let Some(col0) = columns.first() {
            for (v, c) in col0 {
                if let Value::Int64(id) = v {
                    cat_map.insert(*id, *c);
                }
            }
        }
        Some(
            CATEGORIES
                .iter()
                .map(|&(id, _, name)| {
                    json!({
                        "id": id,
                        "name": name,
                        "count": cat_map.get(&id).copied().unwrap_or(0),
                    })
                })
                .collect(),
        )
    } else {
        None
    };

    // base + 0: brand
    let brand_facets = text_counts_json(columns.get(base), BRANDS);

    // base + 1: color
    let mut color_map: BTreeMap<&str, usize> = BTreeMap::new();
    if let Some(col2) = columns.get(base + 1) {
        for (v, c) in col2 {
            if let Value::Text(s) = v {
                color_map.insert(s.as_ref(), *c);
            }
        }
    }
    let color_facets: Vec<serde_json::Value> = COLORS
        .iter()
        .map(|cd| {
            json!({
                "value": cd.name,
                "hex": cd.hex,
                "count": color_map.get(cd.name).copied().unwrap_or(0),
            })
        })
        .collect();

    // base + 2: warranty_months
    let mut w_map: BTreeMap<i64, usize> = BTreeMap::new();
    if let Some(col3) = columns.get(base + 2) {
        for (v, c) in col3 {
            if let Value::Int64(w) = v {
                w_map.insert(*w, *c);
            }
        }
    }
    let warranty_facets: Vec<serde_json::Value> = WARRANTIES
        .iter()
        .map(|&w| {
            json!({
                "value": w,
                "label": format!("{} yr{}", w / 12, if w > 12 { "s" } else { "" }),
                "count": w_map.get(&w).copied().unwrap_or(0),
            })
        })
        .collect();

    // base + 3: in_stock
    let mut in_stock_true = 0usize;
    let mut in_stock_false = 0usize;
    if let Some(col4) = columns.get(base + 3) {
        for (v, c) in col4 {
            match v {
                Value::Bool(true) => in_stock_true = *c,
                Value::Bool(false) => in_stock_false = *c,
                _ => {}
            }
        }
    }

    // base + 4: rating_tenths -> cumulative thresholds (>= 45, >= 40, >= 35, >= 30)
    let mut rating_buckets = [0usize; 4]; // 45, 40, 35, 30
    if let Some(col5) = columns.get(base + 4) {
        for (v, c) in col5 {
            if let Value::Int64(r) = v {
                if *r >= 45 {
                    rating_buckets[0] += *c;
                }
                if *r >= 40 {
                    rating_buckets[1] += *c;
                }
                if *r >= 35 {
                    rating_buckets[2] += *c;
                }
                if *r >= 30 {
                    rating_buckets[3] += *c;
                }
            }
        }
    }
    let rating_facets = json!([
        {"min": 45, "label": "4.5", "count": rating_buckets[0]},
        {"min": 40, "label": "4.0", "count": rating_buckets[1]},
        {"min": 35, "label": "3.5", "count": rating_buckets[2]},
        {"min": 30, "label": "3.0", "count": rating_buckets[3]},
    ]);

    // json_columns[0..6]: category-specific text facets; json_columns[6..9]: bool facets.
    let mut cat_text = serde_json::Map::new();
    let mut cat_bool = serde_json::Map::new();
    if let Some(schema) = category_id.and_then(category_by_id) {
        for (i, tf) in schema.text_facets.iter().enumerate() {
            let vals = text_counts_json(json_columns.get(i), tf.values);
            cat_text.insert(tf.key.to_owned(), json!(vals));
        }
        let bool_offset = schema.text_facets.len();
        for (i, bf) in schema.bool_facets.iter().enumerate() {
            let mut t_cnt = 0usize;
            let mut f_cnt = 0usize;
            if let Some(col_b) = json_columns.get(bool_offset + i) {
                for (v, c) in col_b {
                    match v {
                        Value::Bool(true) => t_cnt = *c,
                        Value::Bool(false) => f_cnt = *c,
                        _ => {}
                    }
                }
            }
            cat_bool.insert(bf.key.to_owned(), json!({"true": t_cnt, "false": f_cnt}));
        }
    }

    let mut out = serde_json::Map::new();
    if let Some(cats) = cat_facets {
        out.insert("categories".to_owned(), json!(cats));
    }
    out.insert("brands".to_owned(), json!(brand_facets));
    out.insert("colors".to_owned(), json!(color_facets));
    out.insert("warranties".to_owned(), json!(warranty_facets));
    out.insert(
        "in_stock".to_owned(),
        json!({"true": in_stock_true, "false": in_stock_false}),
    );
    out.insert("ratings".to_owned(), rating_facets);
    out.insert("text".to_owned(), serde_json::Value::Object(cat_text));
    out.insert("bools".to_owned(), serde_json::Value::Object(cat_bool));
    serde_json::Value::Object(out)
}

fn text_counts_json(col: Option<&Vec<(Value, usize)>>, domain: &[&str]) -> Vec<serde_json::Value> {
    let mut map: BTreeMap<&str, usize> = BTreeMap::new();
    if let Some(entries) = col {
        for (v, c) in entries {
            if let Value::Text(s) = v {
                map.insert(s.as_ref(), *c);
            }
        }
    }
    domain
        .iter()
        .map(|&val| {
            json!({
                "value": val,
                "count": map.get(val).copied().unwrap_or(0),
            })
        })
        .collect()
}

fn product_row_to_json(row: rizzdb::NamedRow<'_>) -> Result<serde_json::Value> {
    let cat_id = row.get_i64("category_id")?.unwrap_or(0);
    let schema = category_by_id(cat_id);
    let cat_name = schema.map_or("Other", |c| c.name);
    let cat_icon = schema.map_or("laptop", |c| c.icon);
    let color = row.get_str("color")?.unwrap_or("Obsidian Black");
    let warranty = row.get_i64("warranty_months")?.unwrap_or(24);
    let specs_raw = row.get_json("specs")?.unwrap_or("{}");
    let specs_val: serde_json::Value = serde_json::from_str(specs_raw)
        .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));

    let mut specs = Vec::new();
    let mut highlights = Vec::new();
    if let Some(sc) = schema {
        for (i, tf) in sc.text_facets.iter().enumerate() {
            let val = specs_val
                .get(tf.path)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            specs.push(json!({"label": tf.label, "value": val}));
            if i < 3 {
                highlights.push(val.to_owned());
            }
        }
        for (i, nf) in sc.num_facets.iter().enumerate() {
            let n = specs_val
                .get(nf.path)
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let formatted = if nf.unit == "\"" {
                format!("{n}{}", nf.unit)
            } else {
                format!("{n} {}", nf.unit)
            };
            specs.push(json!({"label": nf.label, "value": formatted}));
            if i == 0 {
                highlights.push(formatted);
            }
        }
        for bf in &sc.bool_facets {
            let b = specs_val
                .get(bf.path)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            specs.push(json!({
                "label": bf.label,
                "value": if b { "Yes" } else { "No" },
            }));
        }
    }

    Ok(json!({
        "id": row.get_i64("id")?,
        "sku": row.get_str("sku")?,
        "name": row.get_str("name")?,
        "category_id": cat_id,
        "category_name": cat_name,
        "category_icon": cat_icon,
        "brand": row.get_str("brand")?,
        "color": color,
        "color_hex": color_hex(color),
        "warranty_months": warranty,
        "price_cents": row.get_i64("price_cents")?,
        "stock": row.get_i64("stock")?,
        "in_stock": row.get_bool("in_stock")?,
        "rating_tenths": row.get_i64("rating_tenths")?,
        "highlights": highlights,
        "specs": specs,
    }))
}

pub(crate) fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn sql_in_text(col_name: &str, vals: &[String]) -> String {
    if vals.len() == 1 {
        format!("{col_name} = '{}'", sql_escape(&vals[0]))
    } else {
        let list: Vec<String> = vals
            .iter()
            .map(|v| format!("'{}'", sql_escape(v)))
            .collect();
        format!("{col_name} IN ({})", list.join(", "))
    }
}

fn build_product_where_conds(f: &ProductFilter) -> Vec<String> {
    let mut conds: Vec<String> = Vec::new();
    if let Some(cid) = f.category_id {
        conds.push(format!("category_id = {cid}"));
    }
    if !f.brands.is_empty() {
        conds.push(sql_in_text("brand", &f.brands));
    }
    if !f.colors.is_empty() {
        conds.push(sql_in_text("color", &f.colors));
    }
    if !f.warranties.is_empty() {
        let list: Vec<String> = f.warranties.iter().map(ToString::to_string).collect();
        conds.push(format!("warranty_months IN ({})", list.join(", ")));
    }
    if let Some(in_stock) = f.in_stock {
        conds.push(format!("in_stock = {in_stock}"));
    }
    if let Some(min_r) = f.min_rating_tenths {
        conds.push(format!("rating_tenths >= {min_r}"));
    }
    if let Some(min_p) = f.min_price_cents {
        conds.push(format!("price_cents >= {min_p}"));
    }
    if let Some(max_p) = f.max_price_cents {
        conds.push(format!("price_cents <= {max_p}"));
    }
    conds
}

fn format_product_cursor(sort: &str, item: &serde_json::Value) -> String {
    let id = item["id"].as_i64().unwrap_or(0);
    match sort {
        "price" | "-price" => format!("{}_{id}", item["price_cents"].as_i64().unwrap_or(0)),
        "rating" | "-rating" => format!("{}_{id}", item["rating_tenths"].as_i64().unwrap_or(0)),
        "id" | "-id" => id.to_string(),
        _ => {
            let bucket = i64::from(item["in_stock"].as_bool().unwrap_or(false));
            let rating = item["rating_tenths"].as_i64().unwrap_or(0);
            format!("{bucket}_{rating}_{id}")
        }
    }
}

/// The product columns a listing shows (`product_row_to_json`).
const PRODUCT_COLUMNS: &[&str] = &[
    "id",
    "sku",
    "name",
    "category_id",
    "brand",
    "color",
    "warranty_months",
    "price_cents",
    "stock",
    "in_stock",
    "rating_tenths",
    "specs",
];

/// The catalog's facet query for `f` (filters and disjunctive selections, no counts), with a
/// full-text match of `text` (ADR-0049: category specs are filtered over `products.specs` JSON).
fn product_facet_query(f: &ProductFilter, text: Option<&str>) -> FacetQuery {
    let mut fq = FacetQuery::table("products");
    if let Some(t) = text {
        fq = fq.matching("idx_products_fts", t);
    }

    // Non-disjunctive range filters (applied to all facet counts).
    if let Some(min_p) = f.min_price_cents {
        fq = fq.filter(col("price_cents").ge(lit(Value::Int64(min_p))));
    }
    if let Some(max_p) = f.max_price_cents {
        fq = fq.filter(col("price_cents").le(lit(Value::Int64(max_p))));
    }

    // Disjunctive selections (OR within each column, AND across columns; each counted
    // column automatically excludes its own selection!).
    if let Some(cid) = f.category_id {
        fq = fq.select("category_id", vec![Value::Int64(cid)]);
    }
    if !f.brands.is_empty() {
        fq = fq.select("brand", f.brands.iter().map(|s| Value::text(s)).collect());
    }
    if !f.colors.is_empty() {
        fq = fq.select("color", f.colors.iter().map(|s| Value::text(s)).collect());
    }
    if !f.warranties.is_empty() {
        fq = fq.select(
            "warranty_months",
            f.warranties.iter().map(|&w| Value::Int64(w)).collect(),
        );
    }
    if let Some(in_stock) = f.in_stock {
        fq = fq.select("in_stock", vec![Value::Bool(in_stock)]);
    }
    if let Some(min_r) = f.min_rating_tenths {
        let vals: Vec<Value> = (min_r.clamp(30, 50)..=50).map(Value::Int64).collect();
        fq = fq.select("rating_tenths", vals);
    }

    if let Some(schema) = f.category_id.and_then(category_by_id) {
        for (i, nf) in schema.num_facets.iter().enumerate() {
            let lo = f.attr_n_min[i].map_or(Bound::Unbounded, |v| Bound::Included(Value::Int64(v)));
            let hi = f.attr_n_max[i].map_or(Bound::Unbounded, |v| Bound::Included(Value::Int64(v)));
            if !matches!((&lo, &hi), (Bound::Unbounded, Bound::Unbounded)) {
                fq = fq.filter_json_range("specs", nf.path, DataType::Int64, lo, hi);
            }
        }
        for (i, tf) in schema.text_facets.iter().enumerate() {
            if !f.attr_s[i].is_empty() {
                fq = fq.select_json(
                    "specs",
                    tf.path,
                    f.attr_s[i].iter().map(|s| Value::text(s)).collect(),
                );
            }
        }
        for (i, bf) in schema.bool_facets.iter().enumerate() {
            if let Some(bv) = f.attr_b[i] {
                fq = fq.select_json("specs", bf.path, vec![Value::Bool(bv)]);
            }
        }
    }
    fq
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => json!(b),
        Value::Int16(n) => json!(n),
        Value::Int32(n) => json!(n),
        Value::Int64(n) => json!(n),
        Value::Float32(f) => json!(f.get()),
        Value::Float64(f) => json!(f.get()),
        Value::Text(s) => json!(s.as_ref()),
        Value::Json(j) => json!(j.as_str()),
        other => json!(other.pg_text().unwrap_or_default()),
    }
}
