//! Business logic, native roaring-bitmap disjunctive faceting, typeahead search,
//! transactional checkout, and cohort analytics for the demo e-shop.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for the UI SQL inspector

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use rizzdb::events::{CohortQuery, EventExpr, EventStore};
use rizzdb::{Database, FacetPath, FacetQuery, Result, Value, col, fts_tokenize, lit};
use serde_json::json;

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
}

impl QueryTrace {
    fn to_json(&self) -> serde_json::Value {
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
        }
        v
    }
}

/// Splits a free-text query into the category it names and the rest of the text.
///
/// Product names do not contain the category ("Kinetix Apex Book 17" is a laptop), so the full-text
/// index finds nothing for "laptop" or "keyboards". A query word in a category's `keywords`
/// (`"smart home"` as two words) selects that category; the other words stay full-text. `None`
/// when no word names a category, or when words name two different ones (then it stays text).
pub(crate) fn category_from_query(raw_q: &str) -> Option<(i64, String)> {
    let toks = fts_tokenize(raw_q, false);
    let named = |word: &str| {
        CATEGORY_SCHEMAS
            .iter()
            .find(|c| c.keywords.contains(&word))
            .map(|c| c.id)
    };
    let mut found: Option<i64> = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let pair = toks.get(i + 1).map(|next| format!("{} {next}", toks[i]));
        let (cid, used) = match pair.as_deref().and_then(named) {
            Some(cid) => (Some(cid), 2),
            None => (named(&toks[i]), 1),
        };
        match cid {
            Some(c) if found.is_none_or(|f| f == c) => found = Some(c),
            Some(_) => return None,
            None => rest.push(&toks[i]),
        }
        i += used;
    }
    found.map(|c| (c, rest.join(" ")))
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
    /// Multi-select category text attributes `attr_s1..attr_s6` (OR within each facet).
    pub attr_s: [Vec<String>; 6],
    /// Optional numeric range lower bounds for `attr_n1..attr_n2`.
    pub attr_n_min: [Option<i64>; 2],
    /// Optional numeric range upper bounds for `attr_n1..attr_n2`.
    pub attr_n_max: [Option<i64>; 2],
    /// Optional boolean feature toggles for `attr_b1..attr_b3`.
    pub attr_b: [Option<bool>; 3],
    /// Optional case-insensitive multi-token search over `search_text`.
    pub q: Option<String>,
    /// Sort mode: `"featured"`, `"price"`, `"-price"`, `"rating"`, `"-rating"`, `"id"`, `"-id"`.
    pub sort: String,
    /// 1-based page number.
    pub page: usize,
    /// Page size (`1..=100`).
    pub limit: usize,
}

const ATTR_S_COLS: [&str; 6] = [
    "attr_s1", "attr_s2", "attr_s3", "attr_s4", "attr_s5", "attr_s6",
];
const ATTR_N_COLS: [&str; 2] = ["attr_n1", "attr_n2"];
const ATTR_B_COLS: [&str; 3] = ["attr_b1", "attr_b2", "attr_b3"];

/// Shared application state for the demo e-shop.
pub struct ShopApp {
    db: Database,
    events: Arc<EventStore>,
    next_order_id: AtomicI64,
    next_item_id: AtomicI64,
    current_week: i64,
}

impl ShopApp {
    /// Wraps an opened & seeded [`Database`] + [`EventStore`].
    ///
    /// The `idx_products_fts` full-text index is managed and persisted by RizzDB itself
    /// (`CREATE FULLTEXT INDEX`), so startup requires zero table scans.
    pub fn new(db: Database, events: Arc<EventStore>) -> Result<Self> {
        let max_order = db
            .query("SELECT MAX(id) AS m FROM orders")?
            .row(0)
            .get_i64("m")?
            .unwrap_or(0);
        let max_item = db
            .query("SELECT MAX(id) AS m FROM order_items")?
            .row(0)
            .get_i64("m")?
            .unwrap_or(0);

        Ok(Self {
            db,
            events,
            next_order_id: AtomicI64::new(max_order + 1),
            next_item_id: AtomicI64::new(max_item + 1),
            current_week: 11,
        })
    }

    /// Consumes `self` and cleanly closes the underlying database.
    pub fn close(self) -> Result<()> {
        let _ = self.events.flush();
        drop(self.events);
        self.db.close()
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
        let (fc, path) = self.db.facets(&fq)?;
        traces.push(QueryTrace {
            sql: format!("FACETS products [{path:?}] count(category_id)"),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
    pub fn suggest(&self, raw_q: &str, category_id: Option<i64>) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let tokens = fts_tokenize(raw_q, false);
        if tokens.is_empty() {
            return Ok(json!({
                "query": raw_q,
                "categories": [],
                "brands": [],
                "specs": [],
                "products": [],
                "queries": [],
            }));
        }

        let norm_matches = |hay: &str| -> bool {
            let hay_toks = fts_tokenize(hay, true);
            tokens
                .iter()
                .all(|qt| hay_toks.iter().any(|ht| ht.starts_with(qt.as_str())))
        };

        // 1. Matching categories (by name, slug, tagline, or noun).
        let mut cat_matches = Vec::new();
        for c in CATEGORY_SCHEMAS {
            let hay = format!("{} {} {} {}", c.name, c.slug, c.tagline, c.nouns.join(" "));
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

        // 3. Matching category-specific attribute values (jump directly into category + facet!).
        let mut spec_matches = Vec::new();
        for c in CATEGORY_SCHEMAS {
            if let Some(cid) = category_id
                && c.id != cid
            {
                continue;
            }
            for tf in &c.text_facets {
                for &val in tf.values {
                    let hay = format!("{} {} {}", tf.label, val, c.name);
                    if norm_matches(&hay) {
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

        // 4. Top 6 products. A query that names a category ("laptop") shows that category's
        //    best-rated products (ordered index, no full text: product names do not contain
        //    the category word), or full-text matches of its other words within the category.
        let resolved =
            category_from_query(raw_q).filter(|(cid, _)| category_id.is_none_or(|c| c == *cid));
        let (text_q, want_cat) = match &resolved {
            Some((cid, rest)) => (rest.as_str(), Some(*cid)),
            None => (raw_q, category_id),
        };
        let rows = if text_q.trim().is_empty() {
            let cid = want_cat.unwrap_or(0);
            let sql = format!(
                "SELECT id, sku, name, category_id, brand, color, price_cents, in_stock, rating_tenths \
                 FROM products WHERE category_id = {cid} ORDER BY rating_tenths DESC, id DESC LIMIT 6"
            );
            let t0 = Instant::now();
            let (rs, stats) = self.db.query_with_stats(&sql)?;
            traces.push(QueryTrace {
                sql,
                ms: t0.elapsed().as_secs_f64() * 1_000.0,
                start_unix_ns: crate::otel::unix_ns_at(t0),
                rows: rs.len(),
                plan: Some(stats.plan),
                rows_fetched: Some(stats.rows_fetched),
                ordered_entries_asked: Some(stats.ordered_entries_asked),
            });
            rs
        } else {
            let t_fts = Instant::now();
            let fts_res = self.db.fts_search(
                "idx_products_fts",
                text_q,
                if want_cat.is_some() { 48 } else { 6 },
            )?;
            let fts_ms = t_fts.elapsed().as_secs_f64() * 1_000.0;
            let typo_tag = if fts_res.used_typo_fallback {
                ", typo-tolerant"
            } else {
                ""
            };
            traces.push(QueryTrace {
                sql: format!(
                    "FTS INDEX idx_products_fts [Roaring+BM25{typo_tag}] \"{}\" -> {} hits",
                    text_q.trim(),
                    fts_res.total_hits
                ),
                ms: fts_ms,
                start_unix_ns: crate::otel::unix_ns_at(t_fts),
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
            if let Some(req_cid) = want_cat
                && cid != req_cid
            {
                continue;
            }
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

    /// Faceted catalog search, true disjunctive facet counts, sorting, and pagination.
    pub fn list_products(&self, f: &ProductFilter) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let limit = f.limit.clamp(1, 100);
        let page = f.page.max(1);
        let offset = (page - 1) * limit;

        let raw_q = f.q.as_deref().unwrap_or("").trim();
        let tokens = fts_tokenize(raw_q, false);

        // A query that names a category ("laptop", "wireless keyboard") lists that category, with
        // the other words as full text; the response says so (`query_category`) for the UI.
        if let Some((cid, rest)) = category_from_query(raw_q)
            && f.category_id.is_none_or(|c| c == cid)
        {
            let mut narrowed = f.clone();
            narrowed.category_id = Some(cid);
            narrowed.q = (!rest.is_empty()).then_some(rest.clone());
            let mut out = self.list_products(&narrowed)?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "query_category".to_owned(),
                    json!({ "id": cid, "rest": rest }),
                );
            }
            return Ok(out);
        }

        // 0. If free-text query is present, resolve via native roaring-bitmap FtsIndex + prepared
        //    PK point lookups (never a full-table LIKE or large IN scan!).
        if !tokens.is_empty() {
            return self.list_products_fts(f, raw_q, page, limit, offset, &mut traces);
        }

        // 1. Compute true disjunctive facet counts + total matched products via native [Bitmap].
        let (total, facet_path_label, facets_json) = self.compute_facets_native(f, &mut traces)?;
        if total == 0 {
            return Ok(json!({
                "total": 0,
                "page": page,
                "limit": limit,
                "facet_path": facet_path_label,
                "items": [],
                "facets": facets_json,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        // 2. Paginated products via SQL (hits OrderedIndex keep=first/last or chunked
        //    early-stopping filter-limit with zero tie expansion thanks to trailing `id`).
        let where_clause = build_product_where(f);
        let order_by = match f.sort.as_str() {
            "price" => "price_cents ASC, id ASC",
            "-price" => "price_cents DESC, id DESC",
            "rating" => "rating_tenths ASC, id ASC",
            "-rating" => "rating_tenths DESC, id DESC",
            "id" => "id ASC",
            "-id" => "id DESC",
            _ => "rating_tenths DESC, id DESC",
        };

        // "Featured" (the default sort) lists in-stock products first, then the sold-out ones,
        // each by rating: the page is cut at the in-stock count (the facet count of
        // `in_stock = true`), and each part is an early-stopping ordered read with `in_stock` as
        // its filter, so no extra index is needed.
        let featured = !matches!(
            f.sort.as_str(),
            "price" | "-price" | "rating" | "-rating" | "id" | "-id"
        );
        let parts: Vec<(String, usize, usize)> = if featured && f.in_stock.is_none() {
            let in_stock_total = facets_json["in_stock"]["true"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let end = offset + limit;
            let mut parts = Vec::new();
            if offset < in_stock_total {
                let mut g = f.clone();
                g.in_stock = Some(true);
                parts.push((
                    build_product_where(&g),
                    end.min(in_stock_total) - offset,
                    offset,
                ));
            }
            if end > in_stock_total {
                let mut g = f.clone();
                g.in_stock = Some(false);
                let skip = offset.saturating_sub(in_stock_total);
                parts.push((
                    build_product_where(&g),
                    end - offset.max(in_stock_total),
                    skip,
                ));
            }
            parts
        } else {
            vec![(where_clause, limit, offset)]
        };

        let mut items = Vec::with_capacity(limit);
        for (where_part, part_limit, part_offset) in parts {
            let list_sql = format!(
                "SELECT id, sku, name, category_id, brand, color, warranty_months, \
                        price_cents, stock, in_stock, rating_tenths, \
                        attr_s1, attr_s2, attr_s3, attr_s4, attr_s5, attr_s6, \
                        attr_n1, attr_n2, attr_b1, attr_b2, attr_b3 \
                 FROM products{where_part} ORDER BY {order_by} LIMIT {part_limit} OFFSET {part_offset}"
            );
            let t0 = Instant::now();
            let (rs, stats) = self.db.query_with_stats(&list_sql)?;
            traces.push(QueryTrace {
                sql: list_sql,
                ms: t0.elapsed().as_secs_f64() * 1_000.0,
                start_unix_ns: crate::otel::unix_ns_at(t0),
                rows: rs.len(),
                plan: Some(stats.plan),
                rows_fetched: Some(stats.rows_fetched),
                ordered_entries_asked: Some(stats.ordered_entries_asked),
            });
            for row in rs.iter() {
                items.push(product_row_to_json(row)?);
            }
        }

        Ok(json!({
            "total": total,
            "page": page,
            "limit": limit,
            "facet_path": facet_path_label,
            "items": items,
            "facets": facets_json,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Native RizzDB roaring-bitmap disjunctive faceting (`Database::facets`).
    fn compute_facets_native(
        &self,
        f: &ProductFilter,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<(usize, &'static str, serde_json::Value)> {
        let mut fq = FacetQuery::table("products");

        // Non-disjunctive range filters (applied to all facet counts).
        if let Some(min_p) = f.min_price_cents {
            fq = fq.filter(col("price_cents").ge(lit(Value::Int64(min_p))));
        }
        if let Some(max_p) = f.max_price_cents {
            fq = fq.filter(col("price_cents").le(lit(Value::Int64(max_p))));
        }
        for (i, col_name) in ATTR_N_COLS.iter().enumerate() {
            if let Some(v) = f.attr_n_min[i] {
                fq = fq.filter(col(col_name).ge(lit(Value::Int64(v))));
            }
            if let Some(v) = f.attr_n_max[i] {
                fq = fq.filter(col(col_name).le(lit(Value::Int64(v))));
            }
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

        let has_cat = f.category_id.is_some();
        if has_cat {
            for (i, col_name) in ATTR_S_COLS.iter().enumerate() {
                if !f.attr_s[i].is_empty() {
                    fq = fq.select(
                        col_name,
                        f.attr_s[i].iter().map(|s| Value::text(s)).collect(),
                    );
                }
            }
            for (i, col_name) in ATTR_B_COLS.iter().enumerate() {
                if let Some(bv) = f.attr_b[i] {
                    fq = fq.select(col_name, vec![Value::Bool(bv)]);
                }
            }
        }

        // Counted columns: 6 shared + (when category selected) 9 category-specific = 15 facets!
        fq = fq
            .count("category_id")
            .count("brand")
            .count("color")
            .count("warranty_months")
            .count("in_stock")
            .count("rating_tenths");
        if has_cat {
            for col_name in ATTR_S_COLS {
                fq = fq.count(col_name);
            }
            for col_name in ATTR_B_COLS {
                fq = fq.count(col_name);
            }
        }

        let num_counted = fq.counts.len();
        let num_sel = fq.selections.len();
        let t0 = Instant::now();
        let (fc, path) = self.db.facets(&fq)?;
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let path_label = match path {
            FacetPath::Bitmap => "Bitmap",
            FacetPath::Fetch => "Fetch",
            FacetPath::Scan => "Scan",
        };
        traces.push(QueryTrace {
            sql: format!(
                "FACETS products [{path_label}] disjunctive({num_counted} facets, {num_sel} active selections)"
            ),
            ms,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: fc.matched,
            plan: Some(format!("FacetPath::{path_label}")),
            ..Default::default()
        });

        let facets_json = format_facet_counts(&fc.columns, f.category_id);
        Ok((fc.matched, path_label, facets_json))
    }

    /// Single-pass engine-managed `FULLTEXT` search (roaring bitmap + BM25 + batched MVCC
    /// `multi_get`), computing true disjunctive facet counts and sorted pagination in one pass.
    fn list_products_fts(
        &self,
        f: &ProductFilter,
        raw_q: &str,
        page: usize,
        limit: usize,
        offset: usize,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<serde_json::Value> {
        const MAX_FTS_FETCH: usize = 400;

        let t_fts = Instant::now();
        let fts_res = self
            .db
            .fts_search("idx_products_fts", raw_q, MAX_FTS_FETCH)?;
        let fts_ms = t_fts.elapsed().as_secs_f64() * 1_000.0;
        let typo_tag = if fts_res.used_typo_fallback {
            ", typo-tolerant"
        } else {
            ""
        };
        traces.push(QueryTrace {
            sql: format!(
                "FTS INDEX idx_products_fts [Roaring+BM25{typo_tag}] \"{raw_q}\" -> {} hits",
                fts_res.total_hits
            ),
            ms: fts_ms,
            start_unix_ns: crate::otel::unix_ns_at(t_fts),
            rows: fts_res.rows.len(),
            plan: Some("FtsIndex idx_products_fts".to_owned()),
            rows_fetched: Some(fts_res.rows.len()),
            ..Default::default()
        });

        if fts_res.total_hits == 0 {
            let empty_facets = format_facet_counts(&[], f.category_id);
            return Ok(json!({
                "total": 0,
                "page": page,
                "limit": limit,
                "facet_path": "FTS",
                "items": [],
                "facets": empty_facets,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        let has_cat = f.category_id.is_some();
        let num_cols = if has_cat { 15 } else { 6 };
        let mut maps: Vec<BTreeMap<Value, usize>> = vec![BTreeMap::new(); num_cols];
        let mut matched_rows: Vec<(usize, i64, i64, i64, serde_json::Value)> = Vec::new();
        let mut matched_in_sample = 0usize;
        let fetched_rows = fts_res.rows.len();

        for (rank, row) in fts_res.rows.iter().enumerate() {
            let price = row.get_i64("price_cents")?.unwrap_or(0);
            if f.min_price_cents.is_some_and(|p| price < p)
                || f.max_price_cents.is_some_and(|p| price > p)
            {
                continue;
            }
            let n_vals = [
                row.get_i64("attr_n1")?.unwrap_or(0),
                row.get_i64("attr_n2")?.unwrap_or(0),
            ];
            if has_cat {
                let mut n_ok = true;
                for (i, &nv) in n_vals.iter().enumerate() {
                    if f.attr_n_min[i].is_some_and(|v| nv < v)
                        || f.attr_n_max[i].is_some_and(|v| nv > v)
                    {
                        n_ok = false;
                        break;
                    }
                }
                if !n_ok {
                    continue;
                }
            }

            let id = row.get_i64("id")?.unwrap_or(0);
            let cid = row.get_i64("category_id")?.unwrap_or(0);
            let brand = row.get_str("brand")?.unwrap_or("");
            let color = row.get_str("color")?.unwrap_or("");
            let warranty = row.get_i64("warranty_months")?.unwrap_or(0);
            let in_stock = row.get_bool("in_stock")?.unwrap_or(false);
            let rating = row.get_i64("rating_tenths")?.unwrap_or(0);

            let s_vals = [
                row.get_str("attr_s1")?.unwrap_or(""),
                row.get_str("attr_s2")?.unwrap_or(""),
                row.get_str("attr_s3")?.unwrap_or(""),
                row.get_str("attr_s4")?.unwrap_or(""),
                row.get_str("attr_s5")?.unwrap_or(""),
                row.get_str("attr_s6")?.unwrap_or(""),
            ];
            let b_vals = [
                row.get_bool("attr_b1")?.unwrap_or(false),
                row.get_bool("attr_b2")?.unwrap_or(false),
                row.get_bool("attr_b3")?.unwrap_or(false),
            ];

            let mut pass = [true; 15];
            pass[0] = f.category_id.is_none_or(|c| cid == c);
            pass[1] = f.brands.is_empty() || f.brands.iter().any(|b| b == brand);
            pass[2] = f.colors.is_empty() || f.colors.iter().any(|c| c == color);
            pass[3] = f.warranties.is_empty() || f.warranties.contains(&warranty);
            pass[4] = f.in_stock.is_none_or(|s| in_stock == s);
            pass[5] = f.min_rating_tenths.is_none_or(|r| rating >= r);
            if has_cat {
                for i in 0..6 {
                    pass[6 + i] =
                        f.attr_s[i].is_empty() || f.attr_s[i].iter().any(|v| v == s_vals[i]);
                }
                for i in 0..3 {
                    pass[12 + i] = f.attr_b[i].is_none_or(|b| b_vals[i] == b);
                }
            }

            let fail_count = pass[..num_cols].iter().filter(|&&p| !p).count();
            if fail_count == 0 {
                matched_in_sample += 1;
                matched_rows.push((rank, price, rating, id, product_row_to_json(row)?));
            }
            if fail_count <= 1 {
                let row_vals: [Value; 15] = [
                    Value::Int64(cid),
                    Value::text(brand),
                    Value::text(color),
                    Value::Int64(warranty),
                    Value::Bool(in_stock),
                    Value::Int64(rating),
                    Value::text(s_vals[0]),
                    Value::text(s_vals[1]),
                    Value::text(s_vals[2]),
                    Value::text(s_vals[3]),
                    Value::text(s_vals[4]),
                    Value::text(s_vals[5]),
                    Value::Bool(b_vals[0]),
                    Value::Bool(b_vals[1]),
                    Value::Bool(b_vals[2]),
                ];
                for idx in 0..num_cols {
                    if fail_count == 0 || !pass[idx] {
                        *maps[idx].entry(row_vals[idx].clone()).or_insert(0) += 1;
                    }
                }
            }
        }

        match f.sort.as_str() {
            "price" => matched_rows.sort_by_key(|&(_, p, _, id, _)| (p, id)),
            "-price" => matched_rows.sort_by_key(|&(_, p, _, id, _)| (std::cmp::Reverse(p), id)),
            "rating" => matched_rows.sort_by_key(|&(_, _, r, id, _)| (r, id)),
            "-rating" => matched_rows.sort_by_key(|&(_, _, r, id, _)| (std::cmp::Reverse(r), id)),
            "id" => matched_rows.sort_by_key(|&(_, _, _, id, _)| id),
            "-id" => matched_rows.sort_by_key(|&(_, _, _, id, _)| std::cmp::Reverse(id)),
            _ => {} // already in BM25 rank order
        }

        let items: Vec<serde_json::Value> = matched_rows
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, _, _, _, v)| v)
            .collect();

        let columns: Vec<Vec<(Value, usize)>> =
            maps.into_iter().map(|m| m.into_iter().collect()).collect();
        let facets_json = format_facet_counts(&columns, f.category_id);

        // If no extra non-FTS filters removed rows, report exact total FTS hits from roaring bitmap.
        let total = if matched_in_sample == fetched_rows {
            fts_res.total_hits as usize
        } else {
            matched_in_sample
        };

        Ok(json!({
            "total": total,
            "page": page,
            "limit": limit,
            "facet_path": "FTS",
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
                    price_cents, stock, in_stock, rating_tenths, \
                    attr_s1, attr_s2, attr_s3, attr_s4, attr_s5, attr_s6, \
                    attr_n1, attr_n2, attr_b1, attr_b2, attr_b3 \
             FROM products WHERE id = {product_id}"
        );
        let t0 = Instant::now();
        let (rs, stats) = self.db.query_with_stats(&sql)?;
        traces.push(QueryTrace {
            sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
        let upd = self
            .db
            .prepare("UPDATE products SET stock = $1, in_stock = $2 WHERE id = $3")?;
        let ins_order = self
            .db
            .prepare("INSERT INTO orders VALUES ($1, $2, $3, $4, $5)")?;
        let ins_item = self
            .db
            .prepare("INSERT INTO order_items VALUES ($1, $2, $3, $4, $5, $6, $7)")?;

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
        }

        conn.execute_prepared(
            &ins_order,
            &[
                Value::Int64(order_id),
                Value::Int64(user_id),
                Value::text("paid"),
                Value::Int64(total_cents),
                Value::Int64(self.current_week),
            ],
        )?;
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
        let _ = self.events.mark("purchase", self.current_week, uid)?;
        let _ = self.events.flush();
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

    /// Recent orders for `user_id`.
    pub fn list_orders(&self, user_id: i64, limit: usize) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 50);
        let sql = format!(
            "SELECT id, user_id, status, total_cents, week FROM orders \
             WHERE user_id = {user_id} ORDER BY id DESC LIMIT {lim}"
        );
        let t0 = Instant::now();
        let (rs, stats) = self.db.query_with_stats(&sql)?;
        traces.push(QueryTrace {
            sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        let mut orders = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            orders.push(json!({
                "id": row.get_i64("id")?,
                "user_id": row.get_i64("user_id")?,
                "status": row.get_str("status")?,
                "total_cents": row.get_i64("total_cents")?,
                "week": row.get_i64("week")?,
            }));
        }
        Ok(json!({
            "orders": orders,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Combined SQL OLAP + `rizzdb-events` funnel & `12×8` retention cohort dashboard.
    pub fn analytics(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();

        // 1. Order KPIs by status.
        let status_sql = "SELECT status, COUNT(*) AS cnt, SUM(total_cents) AS rev FROM orders GROUP BY status ORDER BY rev DESC";
        let t0 = Instant::now();
        let (status_rs, stats) = self.db.query_with_stats(status_sql)?;
        traces.push(QueryTrace {
            sql: status_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
        let (cat_rs, stats) = self.db.query_with_stats(cat_sql)?;
        traces.push(QueryTrace {
            sql: cat_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
        let (top_rs, stats) = self.db.query_with_stats(top_sql)?;
        traces.push(QueryTrace {
            sql: top_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
        let c_signup = self.events.count(&e_signup);
        let c_view = self.events.count(&e_signup.clone().and(e_view.clone()));
        let c_cart = self.events.count(&e_signup.clone().and(e_cart.clone()));
        let c_purchase = self.events.count(&e_signup.and(e_purchase));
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
        });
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

    /// Safe read-only SQL playground (`SELECT` / `WITH` / `EXPLAIN` only).
    pub fn run_readonly_sql(
        &self,
        sql: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(Err("empty SQL query".to_owned()));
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
        let res = self.db.execute(trimmed)?;
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        match res {
            rizzdb::SqlResult::Query(rs) => {
                let cols: Vec<String> = rs.columns().iter().map(|(n, _)| n.clone()).collect();
                let all_rows = rs.to_rows();
                let total_rows = all_rows.len();
                let capped: Vec<Vec<serde_json::Value>> = all_rows
                    .into_iter()
                    .take(200)
                    .map(|r| r.iter().map(value_to_json).collect())
                    .collect();
                let trace = QueryTrace {
                    sql: trimmed.to_owned(),
                    ms,
                    start_unix_ns: crate::otel::unix_ns_at(t0),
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
        let rs = self.db.query(sql)?;
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let val = rs.row(0).get_i64("c")?.unwrap_or(0);
        traces.push(QueryTrace {
            sql: sql.to_owned(),
            ms,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 1,
            ..Default::default()
        });
        Ok(val)
    }
}

fn format_facet_counts(
    columns: &[Vec<(Value, usize)>],
    category_id: Option<i64>,
) -> serde_json::Value {
    // 0: category_id
    let mut cat_map: BTreeMap<i64, usize> = BTreeMap::new();
    if let Some(col0) = columns.first() {
        for (v, c) in col0 {
            if let Value::Int64(id) = v {
                cat_map.insert(*id, *c);
            }
        }
    }
    let cat_facets: Vec<serde_json::Value> = CATEGORIES
        .iter()
        .map(|&(id, _, name)| {
            json!({
                "id": id,
                "name": name,
                "count": cat_map.get(&id).copied().unwrap_or(0),
            })
        })
        .collect();

    // 1: brand
    let brand_facets = text_counts_json(columns.get(1), BRANDS);

    // 2: color
    let mut color_map: BTreeMap<&str, usize> = BTreeMap::new();
    if let Some(col2) = columns.get(2) {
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

    // 3: warranty_months
    let mut w_map: BTreeMap<i64, usize> = BTreeMap::new();
    if let Some(col3) = columns.get(3) {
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

    // 4: in_stock
    let mut in_stock_true = 0usize;
    let mut in_stock_false = 0usize;
    if let Some(col4) = columns.get(4) {
        for (v, c) in col4 {
            match v {
                Value::Bool(true) => in_stock_true = *c,
                Value::Bool(false) => in_stock_false = *c,
                _ => {}
            }
        }
    }

    // 5: rating_tenths -> cumulative thresholds (>= 45, >= 40, >= 35, >= 30)
    let mut rating_buckets = [0usize; 4]; // 45, 40, 35, 30
    if let Some(col5) = columns.get(5) {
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

    // 6..15: category-specific facets (when category_id is selected).
    let mut cat_text = serde_json::Map::new();
    let mut cat_bool = serde_json::Map::new();
    if let Some(schema) = category_id.and_then(category_by_id) {
        for (i, tf) in schema.text_facets.iter().enumerate() {
            let vals = text_counts_json(columns.get(6 + i), tf.values);
            cat_text.insert(tf.key.to_owned(), json!(vals));
        }
        for (i, bf) in schema.bool_facets.iter().enumerate() {
            let mut t_cnt = 0usize;
            let mut f_cnt = 0usize;
            if let Some(col_b) = columns.get(12 + i) {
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

    json!({
        "categories": cat_facets,
        "brands": brand_facets,
        "colors": color_facets,
        "warranties": warranty_facets,
        "in_stock": {"true": in_stock_true, "false": in_stock_false},
        "ratings": rating_facets,
        "text": cat_text,
        "bools": cat_bool,
    })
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

    let s_vals = [
        row.get_str("attr_s1")?.unwrap_or(""),
        row.get_str("attr_s2")?.unwrap_or(""),
        row.get_str("attr_s3")?.unwrap_or(""),
        row.get_str("attr_s4")?.unwrap_or(""),
        row.get_str("attr_s5")?.unwrap_or(""),
        row.get_str("attr_s6")?.unwrap_or(""),
    ];
    let n_vals = [
        row.get_i64("attr_n1")?.unwrap_or(0),
        row.get_i64("attr_n2")?.unwrap_or(0),
    ];
    let b_vals = [
        row.get_bool("attr_b1")?.unwrap_or(false),
        row.get_bool("attr_b2")?.unwrap_or(false),
        row.get_bool("attr_b3")?.unwrap_or(false),
    ];

    let mut specs = Vec::new();
    let mut highlights = Vec::new();
    if let Some(sc) = schema {
        for (i, tf) in sc.text_facets.iter().enumerate() {
            specs.push(json!({"label": tf.label, "value": s_vals[i]}));
            if i < 3 {
                highlights.push(s_vals[i].to_owned());
            }
        }
        for (i, nf) in sc.num_facets.iter().enumerate() {
            let formatted = if nf.unit == "\"" {
                format!("{}{}", n_vals[i], nf.unit)
            } else {
                format!("{} {}", n_vals[i], nf.unit)
            };
            specs.push(json!({"label": nf.label, "value": formatted}));
            if i == 0 {
                highlights.push(formatted);
            }
        }
        for (i, bf) in sc.bool_facets.iter().enumerate() {
            specs.push(json!({
                "label": bf.label,
                "value": if b_vals[i] { "Yes" } else { "No" },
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

fn sql_escape(s: &str) -> String {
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

fn build_product_where(f: &ProductFilter) -> String {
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
    if f.category_id.is_some() {
        for (i, col_name) in ATTR_S_COLS.iter().enumerate() {
            if !f.attr_s[i].is_empty() {
                conds.push(sql_in_text(col_name, &f.attr_s[i]));
            }
        }
        for (i, col_name) in ATTR_N_COLS.iter().enumerate() {
            if let Some(v) = f.attr_n_min[i] {
                conds.push(format!("{col_name} >= {v}"));
            }
            if let Some(v) = f.attr_n_max[i] {
                conds.push(format!("{col_name} <= {v}"));
            }
        }
        for (i, col_name) in ATTR_B_COLS.iter().enumerate() {
            if let Some(bv) = f.attr_b[i] {
                conds.push(format!("{col_name} = {bv}"));
            }
        }
    }
    if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    }
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => json!(b),
        Value::Int64(n) => json!(n),
        Value::Float64(f) => json!(f.get()),
        Value::Text(s) => json!(s.as_ref()),
        other => json!(other.pg_text().unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use super::category_from_query;

    #[test]
    fn a_query_naming_a_category_resolves_to_it() {
        assert_eq!(category_from_query("laptop"), Some((1, String::new())));
        assert_eq!(category_from_query("Keyboards"), Some((4, String::new())));
        assert_eq!(
            category_from_query("wireless keyboard"),
            Some((4, "wireless".to_owned()))
        );
        assert_eq!(
            category_from_query("NordTech SSD 2 TB"),
            Some((5, "nordtech 2 tb".to_owned()))
        );
        assert_eq!(
            category_from_query("smart home hub"),
            Some((8, "hub".to_owned()))
        );
        // No category word, or two different categories: stays full text.
        assert_eq!(category_from_query("oled"), None);
        assert_eq!(category_from_query("laptop monitor"), None);
        assert_eq!(category_from_query(""), None);
    }
}
