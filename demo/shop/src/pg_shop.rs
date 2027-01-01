//! Stateless decoupled `demo-shop` web backend communicating strictly with an external
//! `rizzdb-server` over the PostgreSQL wire protocol (`pgwire`) and scraping `/metrics` for OTel.
#![allow(clippy::disallowed_methods)] // HTTP server + wall-clock SQL latency tracing

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::facets::{CATEGORY_SCHEMAS, COLORS, WARRANTIES, category_by_id, color_hex};
use crate::http_server::{HttpRequest, HttpResponse, HttpServer, HttpServerConfig, percent_decode};
use crate::otel_pg::{DEFAULT_RETENTION_SECS, LogRow, MAX_PUBLIC_OTLP_BYTES, PgOtelStore, SpanRow};
use crate::pg_pool::{PgConfig, PgPool, PgResult, PgRow};
use crate::seed::BRANDS;

static STARTED_UNIX_NS: OnceLock<u64> = OnceLock::new();
static OPEN_MS: OnceLock<f64> = OnceLock::new();

/// Records how long this process took to open/connect, reported by `GET /api/memory`.
pub fn record_open_ms(ms: f64) {
    OPEN_MS.get_or_init(|| ms);
}

/// Resolves the default frontend assets root (`RIZZDB_ASSETS_DIR`, or `demo/web/dist`).
#[must_use]
pub fn default_assets_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("RIZZDB_ASSETS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from("demo/web/dist")
}

/// Resolves a shop frontend bundle filename under `assets_dir` (`shop/<name>` or `<name>`).
pub(crate) fn resolve_shop_asset_path(assets_dir: &Path, filename: &str) -> PathBuf {
    let nested = assets_dir.join("shop").join(filename);
    if nested.is_file() {
        return nested;
    }
    let direct = assets_dir.join(filename);
    if direct.is_file() || assets_dir.file_name().is_some_and(|n| n == "shop") {
        return direct;
    }
    nested
}

const INDEX_HTML: &str = include_str!("../assets/index.html");

const OTEL_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>RizzDB Observability — Traces, Logs &amp; Metrics</title>
  <link rel="icon" href="data:," />
  <link rel="stylesheet" href="/otel.css" />
</head>
<body>
  <div id="app"></div>
  <script src="/otel.js"></script>
</body>
</html>
"#;

/// Recorded SQL span attached to an in-flight request before batched persistence into `otel_spans`.
#[derive(Clone, Debug)]
struct RecordedSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: String,
    sql: String,
    ms: f64,
    rows: usize,
    start_ns: u64,
    route: String,
    ok: bool,
}

type TimedQueryOut = (Result<PgResult, String>, RecordedSpan, serde_json::Value);

/// Maximum row count returned by the public `POST /api/sql` read-only explorer (`200` rows;
/// `Execute` fetches `201` rows to set `truncated` accurately without materializing full tables).
const EXPLORER_MAX_ROWS: usize = 200;
/// Maximum byte length of a SQL query accepted by `POST /api/sql` (16 KiB).
const MAX_EXPLORER_SQL_BYTES: usize = 16 * 1024;
/// Upper bound on 1-based page numbers accepted by paginated storefront endpoints.
const MAX_DEMO_PAGE: usize = 100_000;
/// Upper bound on per-line-item and per-order quantities in cart/checkout handlers.
const MAX_DEMO_ITEM_QTY: i64 = 10_000;
/// Maximum UTF-8 character length accepted for a product review title.
const MAX_REVIEW_TITLE_CHARS: usize = 200;
/// Maximum UTF-8 character length accepted for a product review body.
const MAX_REVIEW_BODY_CHARS: usize = 4_096;

/// Stateless web application state backed exclusively by [`PgPool`] connections to `rizzdb-server`.
pub struct PgShopApp {
    pool: Arc<PgPool>,
    readonly_pool: Arc<PgPool>,
    metrics_url: Option<String>,
    otel: PgOtelStore,
    id_seq: AtomicU64,
    watermarks_ready: AtomicBool,
    watermarks_lock: Mutex<()>,
    next_order_id: AtomicI64,
    next_item_id: AtomicI64,
    next_cart_id: AtomicI64,
    next_review_id: AtomicI64,
    next_movement_id: AtomicI64,
    next_order_event_id: AtomicI64,
    next_prod_event_id: AtomicI64,
}

impl PgShopApp {
    /// Constructs a stateless app without opening a TCP connection or querying watermarks yet,
    /// deriving a read-only `/api/sql` pool (`-c default_transaction_read_only=on -c
    /// statement_timeout=5s`) from `cfg`.
    ///
    /// Prefer [`Self::new_lazy_with_readonly`] with an explicit `--readonly-user` credential in
    /// production so read-only enforcement is latched by the engine (`ADR-0105`).
    pub fn new_lazy(cfg: PgConfig, metrics_url: Option<String>) -> Self {
        Self::new_lazy_with_readonly(cfg, None, metrics_url)
    }

    /// Constructs a stateless app with an explicit optional `readonly_cfg` pool dedicated to
    /// `POST /api/sql` (`READONLY_DATABASE_URL` / `--readonly-database-url`).
    pub fn new_lazy_with_readonly(
        cfg: PgConfig,
        readonly_cfg: Option<PgConfig>,
        metrics_url: Option<String>,
    ) -> Self {
        let mut ro_cfg = match readonly_cfg {
            Some(ro) => {
                let has_timeout = ro
                    .options
                    .as_deref()
                    .is_some_and(|o| o.to_ascii_lowercase().contains("statement_timeout"));
                if has_timeout {
                    ro
                } else {
                    ro.with_appended_options("-c statement_timeout=5s")
                }
            }
            None => cfg.clone().with_appended_options(
                "-c default_transaction_read_only=on -c statement_timeout=5s",
            ),
        };
        ro_cfg.reset_session_on_return = true;
        ro_cfg.pool_size = ro_cfg.pool_size.clamp(1, 4);

        let pool = Arc::new(PgPool::new_lazy(cfg));
        let readonly_pool = Arc::new(PgPool::new_lazy(ro_cfg));
        let otel = PgOtelStore::new(Arc::clone(&pool), DEFAULT_RETENTION_SECS);
        Self {
            pool,
            readonly_pool,
            metrics_url,
            otel,
            id_seq: AtomicU64::new(1),
            watermarks_ready: AtomicBool::new(false),
            watermarks_lock: Mutex::new(()),
            next_order_id: AtomicI64::new(1),
            next_item_id: AtomicI64::new(1),
            next_cart_id: AtomicI64::new(1),
            next_review_id: AtomicI64::new(1),
            next_movement_id: AtomicI64::new(1),
            next_order_event_id: AtomicI64::new(1),
            next_prod_event_id: AtomicI64::new(1),
        }
    }

    /// Connects to `rizzdb-server` via `cfg` and initializes sequence watermarks over `pgwire`.
    pub fn connect(cfg: PgConfig, metrics_url: Option<String>) -> Result<Self, String> {
        Self::connect_with_readonly(cfg, None, metrics_url)
    }

    /// Connects both the primary read-write pool and dedicated `POST /api/sql` read-only pool to
    /// `rizzdb-server` and initializes sequence watermarks.
    pub fn connect_with_readonly(
        cfg: PgConfig,
        readonly_cfg: Option<PgConfig>,
        metrics_url: Option<String>,
    ) -> Result<Self, String> {
        let app = Self::new_lazy_with_readonly(cfg, readonly_cfg, metrics_url);
        app.ensure_ready()?;
        Ok(app)
    }

    /// Loads `MAX(id) + 1` sequence watermarks from `rizzdb-server` once, propagating any DB
    /// error so a transient outage never caches `0` as a watermark.
    pub fn ensure_watermarks(&self) -> Result<(), String> {
        if self.watermarks_ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self
            .watermarks_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.watermarks_ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let max_id = |tbl: &str| -> Result<i64, String> {
            let res = self
                .pool
                .query(&format!("SELECT MAX(id) AS m FROM {tbl}"))?;
            Ok(res
                .rows
                .first()
                .and_then(|row| row.get_i64("m"))
                .unwrap_or(0))
        };
        let orders = max_id("orders")?;
        let items = max_id("order_items")?;
        let cart = max_id("cart_items")?;
        let reviews = max_id("reviews")?;
        let movements = max_id("inventory_movements")?;
        let order_events = max_id("order_events")?;
        let prod_events = max_id("product_events")?;
        self.next_order_id
            .store(orders.saturating_add(1), Ordering::Relaxed);
        self.next_item_id
            .store(items.saturating_add(1), Ordering::Relaxed);
        self.next_cart_id
            .store(cart.saturating_add(1), Ordering::Relaxed);
        self.next_review_id
            .store(reviews.saturating_add(1), Ordering::Relaxed);
        self.next_movement_id
            .store(movements.saturating_add(1), Ordering::Relaxed);
        self.next_order_event_id
            .store(order_events.saturating_add(1), Ordering::Relaxed);
        self.next_prod_event_id
            .store(prod_events.saturating_add(1), Ordering::Relaxed);
        self.watermarks_ready.store(true, Ordering::Release);
        Ok(())
    }

    /// Verifies live `rizzdb-server` reachability (`SELECT 1`) across both primary and read-only
    /// pools, and ensures shop watermarks and column-primary OTel tables are ready.
    pub fn ensure_ready(&self) -> Result<(), String> {
        let _ = self.pool.query("SELECT 1")?;
        let _ = self.readonly_pool.query("SELECT 1")?;
        self.ensure_watermarks()?;
        self.otel.ensure_schema()?;
        Ok(())
    }

    /// Flushes any pending async telemetry batches to RizzDB (useful in tests).
    pub fn flush_otel(&self) {
        self.otel.flush();
    }

    fn next_hex_id(&self, width: usize) -> String {
        let seq = self.id_seq.fetch_add(1, Ordering::Relaxed);
        let ts = now_unix_ms();
        let mixed = ts
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(seq.wrapping_mul(0xBF58_476D_1CE4_E5B9));
        if width >= 32 {
            format!("{mixed:016x}{seq:016x}")
        } else {
            format!("{mixed:016x}")
        }
    }

    fn record_http_request(
        &self,
        method: &str,
        route: &str,
        http_status: u16,
        start_ms: u64,
        duration_ms: f64,
        ctx: RequestTraceCtx,
    ) {
        let ok = http_status < 400;
        let db_span_count = ctx.sql_spans.len();
        let db_total_ms: f64 = ctx.sql_spans.iter().map(|s| s.ms).sum();
        let severity = if ok { "INFO" } else { "ERROR" };
        let severity_num = if ok { 9 } else { 17 };
        let body = format!(
            "{method} {route} -> {http_status} in {duration_ms:.1} ms ({db_span_count} pgwire SQL, {db_total_ms:.1} ms db)"
        );

        let start_ns = (start_ms as i64).saturating_mul(1_000_000);
        let dur_us = (duration_ms * 1_000.0).max(0.0) as i64;
        let end_ns = start_ns.saturating_add(dur_us.saturating_mul(1_000));
        let mut spans = Vec::with_capacity(1 + ctx.sql_spans.len());
        spans.push(SpanRow {
            trace_id: ctx.trace_id.clone(),
            span_id: ctx.root_span_id.clone(),
            parent_span_id: String::new(),
            service: "rizzdb-demo-shop".to_owned(),
            name: format!("{method} {route}"),
            kind: 2,
            start_ns,
            end_ns,
            duration_us: dur_us,
            status_code: if ok { 1 } else { 2 },
            http_method: method.to_owned(),
            http_route: route.to_owned(),
            http_status: i32::from(http_status),
            db_statement: String::new(),
            db_plan: String::new(),
            attributes_json: json!({
                "http.method": method,
                "http.route": route,
                "http.status_code": http_status,
                "db.queries": db_span_count,
            })
            .to_string(),
        });
        for sp in ctx.sql_spans {
            let sp_start_ns = (sp.start_ns as i64).max(start_ns);
            let sp_dur_us = (sp.ms * 1_000.0).max(0.0) as i64;
            let sp_end_ns = sp_start_ns.saturating_add(sp_dur_us.saturating_mul(1_000));
            spans.push(SpanRow {
                trace_id: sp.trace_id,
                span_id: sp.span_id,
                parent_span_id: sp.parent_span_id,
                service: "rizzdb-server".to_owned(),
                name: "pgwire.query".to_owned(),
                kind: 3,
                start_ns: sp_start_ns,
                end_ns: sp_end_ns,
                duration_us: sp_dur_us,
                status_code: if sp.ok { 1 } else { 2 },
                http_method: String::new(),
                http_route: sp.route,
                http_status: 0,
                db_statement: sp.sql,
                db_plan: String::new(),
                attributes_json: json!({ "db.rows": sp.rows }).to_string(),
            });
        }
        let logs = vec![LogRow {
            timestamp_ns: start_ns,
            service: "rizzdb-demo-shop".to_owned(),
            severity_num,
            severity_text: severity.to_owned(),
            trace_id: ctx.trace_id,
            span_id: ctx.root_span_id,
            body,
            attributes_json: json!({
                "http.method": method,
                "http.route": route,
                "http.status_code": http_status,
                "duration_ms": round2(duration_ms),
                "db.queries": db_span_count,
                "db.system": "rizzdb-pgwire",
            })
            .to_string(),
        }];
        self.otel.record_async(spans, logs);
    }

    fn execute_timed_one(
        &self,
        route: &str,
        sql: &str,
        trace_id: &str,
        parent_span_id: &str,
    ) -> (Result<PgResult, String>, RecordedSpan, serde_json::Value) {
        let start_ns = now_unix_ns();
        let t0 = Instant::now();
        let res = self.pool.query(sql);
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let (rows, ok) = match &res {
            Ok(r) => (r.rows.len(), true),
            Err(_) => (0, false),
        };
        let span = RecordedSpan {
            trace_id: trace_id.to_owned(),
            span_id: self.next_hex_id(16),
            parent_span_id: parent_span_id.to_owned(),
            sql: sql.to_owned(),
            ms,
            rows,
            start_ns,
            route: route.to_owned(),
            ok,
        };
        let qjson = json!({
            "sql": sql,
            "ms": round3(ms),
            "rows": rows,
            "start_unix_ns": start_ns.to_string(),
        });
        (res, span, qjson)
    }

    fn timed_query(
        &self,
        route: &str,
        sql: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<PgResult, String> {
        let (res, span, qjson) =
            self.execute_timed_one(route, sql, &ctx.trace_id, &ctx.root_span_id);
        ctx.sql_spans.push(span);
        ctx.query_json.push(qjson);
        res
    }

    /// Executes independent read-only SQL queries concurrently across up to 4 pooled `pgwire`
    /// connections, returning results in input order while recording overlapping OTel spans.
    fn timed_queries_parallel(
        &self,
        route: &str,
        sqls: &[String],
        ctx: &mut RequestTraceCtx,
    ) -> Vec<Result<PgResult, String>> {
        let workers = sqls.len().min(self.pool.max_conns().clamp(1, 4));
        if workers <= 1 {
            return sqls
                .iter()
                .map(|sql| self.timed_query(route, sql, ctx))
                .collect();
        }
        let next = AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<TimedQueryOut>>> =
            (0..sqls.len()).map(|_| Mutex::new(None)).collect();
        let trace_id = ctx.trace_id.as_str();
        let parent_span_id = ctx.root_span_id.as_str();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= sqls.len() {
                            break;
                        }
                        let out =
                            self.execute_timed_one(route, &sqls[idx], trace_id, parent_span_id);
                        *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                    }
                });
            }
        });
        let mut results = Vec::with_capacity(sqls.len());
        let mut traces: Vec<(u64, RecordedSpan, serde_json::Value)> =
            Vec::with_capacity(sqls.len());
        for slot in slots {
            let (res, span, qjson) = slot
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every parallel query slot populated");
            traces.push((span.start_ns, span, qjson));
            results.push(res);
        }
        traces.sort_by_key(|(start_ns, _, _)| *start_ns);
        for (_, span, qjson) in traces {
            ctx.sql_spans.push(span);
            ctx.query_json.push(qjson);
        }
        results
    }

    fn health(&self, ctx: &mut RequestTraceCtx) -> Result<serde_json::Value, String> {
        let count = |sql: &str, ctx: &mut RequestTraceCtx| -> Result<i64, String> {
            let res = self.timed_query("/api/health", sql, ctx)?;
            Ok(res
                .rows
                .first()
                .and_then(|row| row.get_i64("c"))
                .unwrap_or(0))
        };
        let products = count("SELECT COUNT(*) AS c FROM products", ctx)?;
        let orders = count("SELECT COUNT(*) AS c FROM orders", ctx)?;
        let users = count("SELECT COUNT(*) AS c FROM users", ctx)?;
        Ok(json!({
            "ok": true,
            "mode": "pgwire",
            "stats": {
                "products": products,
                "orders": orders,
                "users": users,
            },
            "queries": ctx.query_json,
        }))
    }

    fn categories(&self, ctx: &mut RequestTraceCtx) -> Result<serde_json::Value, String> {
        let res = self.timed_query(
            "/api/categories",
            "SELECT category_id, COUNT(*) AS cnt FROM products GROUP BY category_id ORDER BY category_id ASC",
            ctx,
        )?;
        let mut counts = HashMap::new();
        let mut total_products: i64 = 0;
        for row in &res.rows {
            if let (Some(cid), Some(cnt)) = (row.get_i64("category_id"), row.get_i64("cnt")) {
                counts.insert(cid, cnt);
                total_products = total_products.saturating_add(cnt);
            }
        }
        let cats: Vec<serde_json::Value> = CATEGORY_SCHEMAS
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
            .map(|c| json!({ "name": c.name, "hex": c.hex }))
            .collect();
        Ok(json!({
            "total_products": total_products,
            "categories": cats,
            "brands": BRANDS,
            "colors": colors,
            "warranties": WARRANTIES,
            "queries": ctx.query_json,
        }))
    }

    fn suggest(
        &self,
        q: &str,
        cat: Option<i64>,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let trimmed = q.trim();
        let lower = trimmed.to_ascii_lowercase();
        let matched_cats: Vec<serde_json::Value> = CATEGORY_SCHEMAS
            .iter()
            .filter(|c| {
                trimmed.is_empty()
                    || c.name.to_ascii_lowercase().contains(&lower)
                    || c.tagline.to_ascii_lowercase().contains(&lower)
                    || c.slug.contains(&lower)
            })
            .take(4)
            .map(|c| {
                json!({
                    "id": c.id,
                    "slug": c.slug,
                    "name": c.name,
                    "tagline": c.tagline,
                })
            })
            .collect();
        let matched_brands: Vec<serde_json::Value> = BRANDS
            .iter()
            .filter(|b| !trimmed.is_empty() && b.to_ascii_lowercase().contains(&lower))
            .take(4)
            .map(|b| json!({ "brand": b }))
            .collect();

        if trimmed.is_empty() {
            return Ok(json!({
                "query": "",
                "zero_state": true,
                "popular_searches": [
                    { "query": "OLED", "count": 42 },
                    { "query": "NordTech", "count": 38 },
                    { "query": "Mechanical", "count": 29 },
                    { "query": "NVMe", "count": 24 },
                ],
                "categories": matched_cats,
                "brands": [],
                "specs": [],
                "products": [],
                "suggestions": [],
                "queries": ctx.query_json,
            }));
        }

        let esc = sql_escape(trimmed);
        let cat_clause = cat.map_or_else(String::new, |c| format!(" AND category_id = {c}"));
        let sql = format!(
            "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
             FROM products WHERE fts_match('{esc}'){cat_clause} \
             ORDER BY rating_tenths DESC, id DESC LIMIT 6"
        );
        let res = self.timed_query("/api/suggest", &sql, ctx)?;
        let items: Vec<serde_json::Value> = res.rows.iter().map(product_row_json).collect();
        Ok(json!({
            "query": trimmed,
            "categories": matched_cats,
            "brands": matched_brands,
            "specs": [],
            "products": items,
            "suggestions": items,
            "queries": ctx.query_json,
        }))
    }

    fn list_products(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let params = parse_query_params(query_str);
        let q = params.get("q").map(String::as_str).unwrap_or("").trim();
        let cat = params.get("category").and_then(|s| s.parse::<i64>().ok());
        let brands = split_csv(params.get("brand"));
        let colors = split_csv(params.get("color"));
        let warranties: Vec<i64> = split_csv(params.get("warranty"))
            .into_iter()
            .filter_map(|s| s.parse::<i64>().ok())
            .collect();
        let in_stock = params
            .get("in_stock")
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            });
        let min_rating = params.get("min_rating").and_then(|s| s.parse::<i64>().ok());
        let min_price = params.get("min_price").and_then(|s| s.parse::<i64>().ok());
        let max_price = params.get("max_price").and_then(|s| s.parse::<i64>().ok());
        let sort = params.get("sort").map(String::as_str).unwrap_or("featured");
        let (limit, page, offset) = parse_pagination(&params, 24, 100, true)?;
        let stock_filter = params.get("stock").map(String::as_str).unwrap_or("");

        // Tagged predicates so disjunctive facets can cleanly drop their own filter.
        let mut tagged: Vec<(&'static str, String)> = Vec::new();
        if !q.is_empty() {
            tagged.push(("q", format!("fts_match('{}')", sql_escape(q))));
        }
        if let Some(c) = cat {
            tagged.push(("category", format!("category_id = {c}")));
        }
        if !brands.is_empty() {
            let parts: Vec<String> = brands
                .iter()
                .map(|b| format!("'{}'", sql_escape(b)))
                .collect();
            tagged.push(("brand", format!("brand IN ({})", parts.join(", "))));
        }
        if !colors.is_empty() {
            let parts: Vec<String> = colors
                .iter()
                .map(|c| format!("'{}'", sql_escape(c)))
                .collect();
            tagged.push(("color", format!("color IN ({})", parts.join(", "))));
        }
        if !warranties.is_empty() {
            let parts: Vec<String> = warranties.iter().map(i64::to_string).collect();
            tagged.push((
                "warranty",
                format!("warranty_months IN ({})", parts.join(", ")),
            ));
        }
        match in_stock {
            Some(true) => tagged.push(("in_stock", "in_stock = TRUE".to_owned())),
            Some(false) => tagged.push(("in_stock", "in_stock = FALSE".to_owned())),
            None => {}
        }
        match stock_filter {
            "low" => tagged.push(("stock", "stock > 0 AND stock <= 10".to_owned())),
            "out" => tagged.push(("stock", "stock <= 0".to_owned())),
            _ => {}
        }
        if let Some(r) = min_rating {
            tagged.push(("rating", format!("rating_tenths >= {r}")));
        }
        if let Some(p) = min_price {
            tagged.push(("price", format!("price_cents >= {p}")));
        }
        if let Some(p) = max_price {
            tagged.push(("price", format!("price_cents <= {p}")));
        }

        // Category-specific JSON `specs` predicates (`s1..s6`, `n1..n2`, `b1..b3`).
        let cat_schema = cat.and_then(category_by_id);
        let mut json_tagged: Vec<(String, String)> = Vec::new();
        if let Some(schema) = cat_schema {
            for tf in schema.text_facets {
                let vals = split_csv(params.get(tf.key));
                if !vals.is_empty() {
                    let parts: Vec<String> = vals
                        .iter()
                        .map(|v| format!("'{}'", sql_escape(v)))
                        .collect();
                    json_tagged.push((
                        tf.key.to_owned(),
                        format!("specs->>'{}' IN ({})", tf.path, parts.join(", ")),
                    ));
                }
            }
            for nf in schema.num_facets {
                let min_k = format!("min_{}", nf.key);
                let max_k = format!("max_{}", nf.key);
                if let Some(v) = params.get(&min_k).and_then(|s| s.parse::<i64>().ok()) {
                    json_tagged.push((
                        nf.key.to_owned(),
                        format!("JSON_INT(specs, '{}') >= {v}", nf.path),
                    ));
                }
                if let Some(v) = params.get(&max_k).and_then(|s| s.parse::<i64>().ok()) {
                    json_tagged.push((
                        nf.key.to_owned(),
                        format!("JSON_INT(specs, '{}') <= {v}", nf.path),
                    ));
                }
            }
            for bf in schema.bool_facets {
                if let Some(raw) = params.get(bf.key) {
                    match raw.to_ascii_lowercase().as_str() {
                        "true" | "1" => json_tagged
                            .push((bf.key.to_owned(), format!("specs->>'{}' = 'true'", bf.path))),
                        "false" | "0" => json_tagged.push((
                            bf.key.to_owned(),
                            format!("specs->>'{}' = 'false'", bf.path),
                        )),
                        _ => {}
                    }
                }
            }
        }

        let build_where = |exclude: Option<&str>| -> String {
            let mut parts: Vec<&str> = tagged
                .iter()
                .filter(|(k, _)| exclude != Some(*k))
                .map(|(_, sql)| sql.as_str())
                .collect();
            for (k, sql) in &json_tagged {
                if exclude != Some(k.as_str()) {
                    parts.push(sql.as_str());
                }
            }
            if parts.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", parts.join(" AND "))
            }
        };

        let where_sql = build_where(None);
        let order_sql = match sort {
            "price" | "price_asc" => "ORDER BY price_cents ASC, id ASC",
            "-price" | "price_desc" => "ORDER BY price_cents DESC, id DESC",
            "rating" => "ORDER BY rating_tenths ASC, id ASC",
            "-rating" => "ORDER BY rating_tenths DESC, id DESC",
            "id" => "ORDER BY id ASC",
            "-id" | "newest" => "ORDER BY id DESC",
            _ => "ORDER BY rating_tenths DESC, id DESC",
        };

        let brand_where = build_where(Some("brand"));
        let color_where = build_where(Some("color"));
        let warranty_where = build_where(Some("warranty"));
        let stock_where = build_where(Some("in_stock"));
        let rating_where = build_where(Some("rating"));
        let price_where = build_where(Some("price"));
        let cat_where = build_where(Some("category"));

        let mut sqls = vec![
            format!(
                "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
                 FROM products{where_sql} {order_sql} LIMIT {limit} OFFSET {offset}"
            ),
            format!("SELECT COUNT(*) AS c FROM products{where_sql}"),
            format!(
                "SELECT brand, COUNT(*) AS cnt FROM products{brand_where} GROUP BY brand ORDER BY cnt DESC LIMIT 12"
            ),
            format!(
                "SELECT color, COUNT(*) AS cnt FROM products{color_where} GROUP BY color ORDER BY cnt DESC LIMIT 12"
            ),
            format!(
                "SELECT warranty_months, COUNT(*) AS cnt FROM products{warranty_where} GROUP BY warranty_months ORDER BY warranty_months ASC"
            ),
            format!(
                "SELECT in_stock, COUNT(*) AS cnt FROM products{stock_where} GROUP BY in_stock"
            ),
            format!(
                "SELECT \
                 SUM(CASE WHEN rating_tenths >= 45 THEN 1 ELSE 0 END) AS r45, \
                 SUM(CASE WHEN rating_tenths >= 40 THEN 1 ELSE 0 END) AS r40, \
                 SUM(CASE WHEN rating_tenths >= 35 THEN 1 ELSE 0 END) AS r35 \
                 FROM products{rating_where}"
            ),
            format!(
                "SELECT MIN(price_cents) AS mn, MAX(price_cents) AS mx FROM products{price_where}"
            ),
            format!(
                "SELECT category_id, COUNT(*) AS cnt FROM products{cat_where} GROUP BY category_id ORDER BY category_id ASC"
            ),
        ];

        // Category-specific JSON text & boolean facet queries run in the same parallel batch.
        let mut text_keys: Vec<&'static str> = Vec::new();
        let mut bool_keys: Vec<&'static str> = Vec::new();
        if let Some(schema) = cat_schema {
            for tf in schema.text_facets {
                let fw = build_where(Some(tf.key));
                sqls.push(format!(
                    "SELECT specs->>'{}' AS v, COUNT(*) AS cnt FROM products{fw} GROUP BY specs->>'{}' ORDER BY cnt DESC LIMIT 12",
                    tf.path, tf.path
                ));
                text_keys.push(tf.key);
            }
            for bf in schema.bool_facets {
                let fw = build_where(Some(bf.key));
                sqls.push(format!(
                    "SELECT specs->>'{}' AS v, COUNT(*) AS cnt FROM products{fw} GROUP BY specs->>'{}'",
                    bf.path, bf.path
                ));
                bool_keys.push(bf.key);
            }
        }

        let mut results = self
            .timed_queries_parallel("/api/products", &sqls, ctx)
            .into_iter();

        let rows_res = results.next().expect("list query")?;
        let total = results
            .next()
            .expect("count query")?
            .rows
            .first()
            .and_then(|r| r.get_i64("c"))
            .unwrap_or(0);

        let brand_facets = results
            .next()
            .expect("brand facet")
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        json!({
                            "value": row.get_str("brand").unwrap_or(""),
                            "count": row.get_i64("cnt").unwrap_or(0),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let color_facets = results
            .next()
            .expect("color facet")
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        let c = row.get_str("color").unwrap_or("");
                        json!({
                            "value": c,
                            "hex": color_hex(c),
                            "count": row.get_i64("cnt").unwrap_or(0),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let warranty_facets = results
            .next()
            .expect("warranty facet")
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        json!({
                            "value": row.get_i64("warranty_months").unwrap_or(24),
                            "count": row.get_i64("cnt").unwrap_or(0),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let mut stock_true = 0i64;
        let mut stock_false = 0i64;
        if let Ok(r) = results.next().expect("stock facet") {
            for row in &r.rows {
                let cnt = row.get_i64("cnt").unwrap_or(0);
                match row.get_str("in_stock").unwrap_or("") {
                    "t" | "true" | "TRUE" | "1" => stock_true = stock_true.saturating_add(cnt),
                    _ => stock_false = stock_false.saturating_add(cnt),
                }
            }
        }

        let mut r45 = 0i64;
        let mut r40 = 0i64;
        let mut r35 = 0i64;
        if let Ok(r) = results.next().expect("rating facet")
            && let Some(row) = r.rows.first()
        {
            r45 = row.get_i64("r45").unwrap_or(0);
            r40 = row.get_i64("r40").unwrap_or(0);
            r35 = row.get_i64("r35").unwrap_or(0);
        }
        let ratings = vec![
            json!({ "min": 45, "min_tenths": 45, "label": "4.5★ & up", "count": r45 }),
            json!({ "min": 40, "min_tenths": 40, "label": "4.0★ & up", "count": r40 }),
            json!({ "min": 35, "min_tenths": 35, "label": "3.5★ & up", "count": r35 }),
        ];

        let (min_cents, max_cents) = results
            .next()
            .expect("price facet")
            .ok()
            .and_then(|r| {
                r.rows.first().map(|row| {
                    (
                        row.get_i64("mn").unwrap_or(0),
                        row.get_i64("mx").unwrap_or(0),
                    )
                })
            })
            .unwrap_or((0, 0));

        let category_facets = results
            .next()
            .expect("category facet")
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        let cid = row.get_i64("category_id").unwrap_or(1);
                        let sc = category_by_id(cid);
                        json!({
                            "id": cid,
                            "name": sc.map_or("Catalog", |c| c.name),
                            "slug": sc.map_or("catalog", |c| c.slug),
                            "count": row.get_i64("cnt").unwrap_or(0),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let mut text_facets = serde_json::Map::new();
        for key in text_keys {
            let vals = results
                .next()
                .expect("text facet")
                .map(|r| {
                    r.rows
                        .iter()
                        .filter_map(|row| {
                            let v = row.get_str("v")?;
                            if v.is_empty() {
                                return None;
                            }
                            Some(json!({
                                "value": v,
                                "count": row.get_i64("cnt").unwrap_or(0),
                            }))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            text_facets.insert(key.to_owned(), json!(vals));
        }

        let mut bool_facets = serde_json::Map::new();
        for key in bool_keys {
            let mut t_cnt = 0i64;
            let mut f_cnt = 0i64;
            if let Ok(r) = results.next().expect("bool facet") {
                for row in &r.rows {
                    let cnt = row.get_i64("cnt").unwrap_or(0);
                    match row.get_str("v").unwrap_or("") {
                        "true" | "t" | "1" => t_cnt = t_cnt.saturating_add(cnt),
                        _ => f_cnt = f_cnt.saturating_add(cnt),
                    }
                }
            }
            bool_facets.insert(key.to_owned(), json!({ "true": t_cnt, "false": f_cnt }));
        }

        let products: Vec<serde_json::Value> = rows_res.rows.iter().map(product_row_json).collect();
        let has_more = offset.saturating_add(products.len()) < usize::try_from(total).unwrap_or(0);
        let next_cursor = has_more.then(|| page.saturating_add(1).to_string());

        let mut facets_obj = json!({
            "categories": category_facets,
            "brands": brand_facets,
            "brand": brand_facets,
            "colors": color_facets,
            "warranties": warranty_facets,
            "in_stock": { "true": stock_true, "false": stock_false },
            "ratings": ratings,
            "price": { "min_cents": min_cents, "max_cents": max_cents },
        });
        if let Some(map) = facets_obj.as_object_mut() {
            if !text_facets.is_empty() {
                map.insert("text".to_owned(), serde_json::Value::Object(text_facets));
            }
            if !bool_facets.is_empty() {
                map.insert("bools".to_owned(), serde_json::Value::Object(bool_facets));
            }
        }

        Ok(json!({
            "items": products,
            "products": products,
            "total": total,
            "page": page,
            "limit": limit,
            "has_more": has_more,
            "has_prev": page > 1,
            "next_cursor": next_cursor,
            "prev_cursor": (page > 1).then(|| (page - 1).to_string()),
            "facets": facets_obj,
            "queries": ctx.query_json,
        }))
    }

    fn session_customer(
        &self,
        requested_id: Option<i64>,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let uid = requested_id.filter(|&id| id > 0).unwrap_or(1);
        let sql = format!("SELECT id, name, email, city FROM users WHERE id = {uid} LIMIT 1");
        let res = self.timed_query("/api/session/customer", &sql, ctx)?;
        let customer = if let Some(r) = res.rows.first() {
            json!({
                "id": r.get_i64("id").unwrap_or(uid),
                "name": r.get_str("name").unwrap_or("Demo Customer"),
                "email": r.get_str("email").unwrap_or("demo@rizzdb.com"),
                "city": r.get_str("city").unwrap_or("Prague"),
            })
        } else {
            json!({
                "id": 1,
                "name": "Demo Customer",
                "email": "demo@rizzdb.com",
                "city": "Prague",
            })
        };
        Ok(json!({ "customer": customer, "queries": ctx.query_json }))
    }

    fn list_orders(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let params = parse_query_params(query_str);
        let uid = params.get("user_id").and_then(|s| s.parse::<i64>().ok());
        let status = params
            .get("status")
            .map(String::as_str)
            .unwrap_or("")
            .trim();
        let (limit, page, offset) = parse_pagination(&params, 25, 100, false)?;

        let mut conds = Vec::new();
        if let Some(id) = uid {
            conds.push(format!("o.user_id = {id}"));
        }
        if !status.is_empty() {
            conds.push(format!("o.status = '{}'", sql_escape(status)));
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
        let sql = format!(
            "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, o.created_at_ms, u.name AS user_name, u.city AS user_city \
             FROM orders o LEFT JOIN users u ON u.id = o.user_id{where_sql} \
             ORDER BY o.id DESC LIMIT {limit} OFFSET {offset}"
        );
        let res = self.timed_query("/api/orders", &sql, ctx)?;
        let count_where = where_sql.replace("o.", "");
        let total = self
            .timed_query(
                "/api/orders",
                &format!("SELECT COUNT(*) AS c FROM orders{count_where}"),
                ctx,
            )
            .ok()
            .and_then(|r| r.rows.first().and_then(|row| row.get_i64("c")))
            .unwrap_or(res.rows.len() as i64);

        let items: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "user_id": r.get_i64("user_id").unwrap_or(1),
                    "user_name": r.get_str("user_name").unwrap_or("Customer"),
                    "user_city": r.get_str("user_city").unwrap_or("Prague"),
                    "status": r.get_str("status").unwrap_or("paid"),
                    "total_cents": r.get_i64("total_cents").unwrap_or(0),
                    "week": r.get_i64("week").unwrap_or(1),
                    "created_at_ms": r.get_i64("created_at_ms").unwrap_or(0),
                })
            })
            .collect();
        let has_more = offset.saturating_add(items.len()) < usize::try_from(total).unwrap_or(0);
        Ok(json!({
            "items": items,
            "orders": items,
            "total": total,
            "limit": limit,
            "has_more": has_more,
            "has_prev": page > 1,
            "next_cursor": has_more.then(|| page.saturating_add(1).to_string()),
            "prev_cursor": (page > 1).then(|| (page - 1).to_string()),
            "queries": ctx.query_json,
        }))
    }

    fn get_order(&self, id: i64, ctx: &mut RequestTraceCtx) -> Result<serde_json::Value, String> {
        let ord_res = self.timed_query(
            "/api/orders/:id",
            &format!(
                "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, o.created_at_ms, \
                 u.name AS user_name, u.email AS user_email, u.city AS user_city \
                 FROM orders o LEFT JOIN users u ON u.id = o.user_id WHERE o.id = {id} LIMIT 1"
            ),
            ctx,
        )?;
        let Some(o) = ord_res.rows.first() else {
            return Err("order not found".to_owned());
        };
        let items_res = self.timed_query(
            "/api/orders/:id",
            &format!(
                "SELECT oi.product_id, oi.qty, oi.unit_price_cents, oi.line_total_cents, \
                 p.sku, p.name AS product_name \
                 FROM order_items oi LEFT JOIN products p ON p.id = oi.product_id \
                 WHERE oi.order_id = {id} ORDER BY oi.id ASC"
            ),
            ctx,
        )?;
        let items: Vec<serde_json::Value> = items_res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "product_id": r.get_i64("product_id").unwrap_or(0),
                    "sku": r.get_str("sku").unwrap_or(""),
                    "product_name": r.get_str("product_name").unwrap_or("Product"),
                    "qty": r.get_i64("qty").unwrap_or(1),
                    "unit_price_cents": r.get_i64("unit_price_cents").unwrap_or(0),
                    "line_total_cents": r.get_i64("line_total_cents").unwrap_or(0),
                })
            })
            .collect();
        let ship_res = self
            .timed_query(
                "/api/orders/:id",
                &format!(
                    "SELECT s.carrier, s.tracking_no, s.status, w.code AS warehouse_code, w.name AS warehouse_name \
                     FROM shipments s LEFT JOIN warehouses w ON w.id = s.warehouse_id \
                     WHERE s.order_id = {id} LIMIT 1"
                ),
                ctx,
            )
            .ok();
        let shipment = ship_res.and_then(|r| r.rows.first().cloned()).map(|r| {
            json!({
                "carrier": r.get_str("carrier").unwrap_or("DHL Express"),
                "tracking_no": r.get_str("tracking_no").unwrap_or(""),
                "warehouse_code": r.get_str("warehouse_code").unwrap_or("PRG-1"),
                "warehouse_name": r.get_str("warehouse_name").unwrap_or("Prague Central Hub"),
                "status": r.get_str("status").unwrap_or("label_created"),
            })
        });
        let events_res = self
            .timed_query(
                "/api/orders/:id",
                &format!(
                    "SELECT id, from_status, to_status, actor, note \
                     FROM order_events WHERE order_id = {id} ORDER BY id ASC"
                ),
                ctx,
            )
            .ok();
        let events: Vec<serde_json::Value> = events_res
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        json!({
                            "id": row.get_i64("id").unwrap_or(0),
                            "from_status": row.get_str("from_status").unwrap_or(""),
                            "to_status": row.get_str("to_status").unwrap_or(""),
                            "actor": row.get_str("actor").unwrap_or("system"),
                            "note": row.get_str("note").unwrap_or(""),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let status = o.get_str("status").unwrap_or("paid");
        Ok(json!({
            "order": {
                "id": o.get_i64("id").unwrap_or(id),
                "user_id": o.get_i64("user_id").unwrap_or(1),
                "user_name": o.get_str("user_name").unwrap_or("Customer"),
                "user_email": o.get_str("user_email").unwrap_or("demo@rizzdb.com"),
                "user_city": o.get_str("user_city").unwrap_or("Prague"),
                "status": status,
                "total_cents": o.get_i64("total_cents").unwrap_or(0),
                "week": o.get_i64("week").unwrap_or(1),
                "created_at_ms": o.get_i64("created_at_ms").unwrap_or(0),
            },
            "items": items,
            "shipment": shipment,
            "events": events,
            "queries": ctx.query_json,
        }))
    }

    fn get_product(
        &self,
        id: i64,
        manage: bool,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let sql = format!(
            "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months, specs, tags \
             FROM products WHERE id = {id}"
        );
        let res = self.timed_query("/api/products/:id", &sql, ctx)?;
        let Some(r) = res.rows.first() else {
            return Err("product not found".to_owned());
        };
        let cid = r.get_i64("category_id").unwrap_or(1);
        let raw_specs = r.get_str("specs").unwrap_or("{}");
        let mut product = product_row_json(r);
        if let Some(obj) = product.as_object_mut() {
            obj.insert("tags".to_owned(), json!(r.get_str("tags").unwrap_or("")));
            if manage {
                let specs_obj: serde_json::Value =
                    serde_json::from_str(raw_specs).unwrap_or_else(|_| json!({}));
                obj.insert("specs".to_owned(), specs_obj);
            } else {
                let specs_list = decode_specs_json(cid, raw_specs);
                obj.insert("specs".to_owned(), json!(specs_list));
            }
        }

        if manage {
            let (units_all, revenue_all) = self
                .timed_query(
                    "/api/products/:id",
                    &format!(
                        "SELECT SUM(qty) AS u, SUM(line_total_cents) AS r FROM order_items WHERE product_id = {id}"
                    ),
                    ctx,
                )
                .ok()
                .and_then(|s| {
                    s.rows
                        .first()
                        .map(|row| (row.get_i64("u").unwrap_or(0), row.get_i64("r").unwrap_or(0)))
                })
                .unwrap_or((0, 0));

            let movements = self
                .timed_query(
                    "/api/products/:id",
                    &format!(
                        "SELECT m.id, m.delta_qty, m.reason, m.ref_order_id, m.created_at_ms, w.code AS warehouse_code \
                         FROM inventory_movements m LEFT JOIN warehouses w ON w.id = m.warehouse_id \
                         WHERE m.product_id = {id} ORDER BY m.id DESC LIMIT 20"
                    ),
                    ctx,
                )
                .map(|m| {
                    m.rows
                        .iter()
                        .map(|row| {
                            json!({
                                "id": row.get_i64("id").unwrap_or(0),
                                "warehouse_code": row.get_str("warehouse_code").unwrap_or("PRG-1"),
                                "delta_qty": row.get_i64("delta_qty").unwrap_or(0),
                                "reason": row.get_str("reason").unwrap_or("seed"),
                                "ref_order_id": row.get_i64("ref_order_id").unwrap_or(0),
                                "created_at_ms": row.get_i64("created_at_ms").unwrap_or(0),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let reviews = self
                .timed_query(
                    "/api/products/:id",
                    &format!(
                        "SELECT r.id, r.user_id, r.rating, r.title, r.body, r.verified_purchase, r.status, u.name AS user_name \
                         FROM reviews r LEFT JOIN users u ON u.id = r.user_id \
                         WHERE r.product_id = {id} ORDER BY r.id DESC LIMIT 20"
                    ),
                    ctx,
                )
                .map(|rv| {
                    rv.rows
                        .iter()
                        .map(|row| {
                            let verified = matches!(
                                row.get_str("verified_purchase").unwrap_or(""),
                                "t" | "true" | "TRUE" | "1"
                            );
                            json!({
                                "id": row.get_i64("id").unwrap_or(0),
                                "user_id": row.get_i64("user_id").unwrap_or(1),
                                "user_name": row.get_str("user_name").unwrap_or("Customer"),
                                "rating": row.get_i64("rating").unwrap_or(5),
                                "title": row.get_str("title").unwrap_or(""),
                                "body": row.get_str("body").unwrap_or(""),
                                "verified_purchase": verified,
                                "status": row.get_str("status").unwrap_or("published"),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let warehouses: Vec<serde_json::Value> = crate::seed::WAREHOUSES
                .iter()
                .map(|(wid, code, name, city, _)| {
                    json!({ "id": wid, "code": code, "name": name, "city": city })
                })
                .collect();
            let colors: Vec<serde_json::Value> = COLORS
                .iter()
                .map(|c| json!({ "name": c.name, "hex": c.hex }))
                .collect();

            return Ok(json!({
                "product": product,
                "sales": {
                    "units_7d": units_all,
                    "revenue_7d_cents": revenue_all,
                    "units_30d": units_all,
                    "revenue_30d_cents": revenue_all,
                    "units_all": units_all,
                    "revenue_all_cents": revenue_all,
                },
                "movements": movements,
                "reviews": reviews,
                "warehouses": warehouses,
                "colors": colors,
                "brands": BRANDS,
                "warranties": WARRANTIES,
                "related": [],
                "queries": ctx.query_json,
            }));
        }

        let related = self
            .timed_query(
                "/api/products/:id",
                &format!(
                    "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
                     FROM products WHERE category_id = {cid} AND id != {id} \
                     ORDER BY rating_tenths DESC, id DESC LIMIT 4"
                ),
                ctx,
            )
            .map(|rel| rel.rows.iter().map(product_row_json).collect::<Vec<_>>())
            .unwrap_or_default();

        Ok(json!({
            "product": product,
            "related": related,
            "queries": ctx.query_json,
        }))
    }

    fn list_reviews(
        &self,
        product_id: i64,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let params = parse_query_params(query_str);
        let (limit, page, offset) = parse_pagination(&params, 20, 100, false)?;

        let stats_res = self.timed_query(
            "/api/products/:id/reviews",
            &format!(
                "SELECT COUNT(*) AS cnt, SUM(rating) AS sum_r \
                 FROM reviews WHERE product_id = {product_id} AND status = 'published'"
            ),
            ctx,
        )?;
        let (total, avg_rating) = stats_res
            .rows
            .first()
            .map(|r| {
                let c = r.get_i64("cnt").unwrap_or(0);
                let s = r.get_i64("sum_r").unwrap_or(0);
                let avg = if c > 0 { s as f64 / c as f64 } else { 0.0 };
                (c, (avg * 10.0).round() / 10.0)
            })
            .unwrap_or((0, 0.0));

        let rows_res = self.timed_query(
            "/api/products/:id/reviews",
            &format!(
                "SELECT r.id, r.rating, r.title, r.body, r.verified_purchase, \
                 u.name AS user_name, u.city AS user_city \
                 FROM reviews r LEFT JOIN users u ON u.id = r.user_id \
                 WHERE r.product_id = {product_id} AND r.status = 'published' \
                 ORDER BY r.id DESC LIMIT {limit} OFFSET {offset}"
            ),
            ctx,
        )?;
        let reviews: Vec<serde_json::Value> = rows_res
            .rows
            .iter()
            .map(|r| {
                let verified = matches!(
                    r.get_str("verified_purchase").unwrap_or(""),
                    "t" | "true" | "TRUE" | "1"
                );
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "user_name": r.get_str("user_name").unwrap_or("Verified Customer"),
                    "user_city": r.get_str("user_city").unwrap_or("Prague"),
                    "rating": r.get_i64("rating").unwrap_or(5),
                    "title": r.get_str("title").unwrap_or(""),
                    "body": r.get_str("body").unwrap_or(""),
                    "verified_purchase": verified,
                })
            })
            .collect();
        let has_more = offset.saturating_add(reviews.len()) < usize::try_from(total).unwrap_or(0);
        Ok(json!({
            "total": total,
            "count": total,
            "avg_rating": avg_rating,
            "has_more": has_more,
            "next_cursor": has_more.then(|| page.saturating_add(1).to_string()),
            "reviews": reviews,
            "queries": ctx.query_json,
        }))
    }

    fn create_review(
        &self,
        product_id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let user_id = body.get("user_id").and_then(|v| v.as_i64()).unwrap_or(1);
        let rating = body
            .get("rating")
            .and_then(|v| v.as_i64())
            .unwrap_or(5)
            .clamp(1, 5);
        let title = body
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let review_body = body
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if product_id <= 0 {
            return Err(format!("product {product_id} not found"));
        }
        if title.is_empty() || review_body.is_empty() {
            return Err("title and body are required".to_owned());
        }
        if title.chars().count() > MAX_REVIEW_TITLE_CHARS {
            return Err(format!(
                "title must be at most {MAX_REVIEW_TITLE_CHARS} characters"
            ));
        }
        if review_body.chars().count() > MAX_REVIEW_BODY_CHARS {
            return Err(format!(
                "body must be at most {MAX_REVIEW_BODY_CHARS} characters"
            ));
        }
        let exists = self.timed_query(
            "/api/products/:id/reviews",
            &format!("SELECT id FROM products WHERE id = {product_id}"),
            ctx,
        )?;
        if exists.rows.is_empty() {
            return Err(format!("product {product_id} not found"));
        }
        self.ensure_watermarks()?;
        let rid = self.next_review_id.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms() as i64;
        self.timed_query(
            "/api/products/:id/reviews",
            &format!(
                "INSERT INTO reviews (id, product_id, user_id, rating, title, body, verified_purchase, status, created_at_ms) \
                 VALUES ({rid}, {product_id}, {user_id}, {rating}, '{}', '{}', TRUE, 'published', {now_ms})",
                sql_escape(title),
                sql_escape(review_body)
            ),
            ctx,
        )?;
        let new_rating_tenths = self
            .timed_query(
                "/api/products/:id/reviews",
                &format!(
                    "SELECT COUNT(*) AS cnt, SUM(rating) AS sum_r FROM reviews WHERE product_id = {product_id} AND status = 'published'"
                ),
                ctx,
            )
            .ok()
            .and_then(|r| r.rows.first().cloned())
            .map(|r| {
                let c = r.get_i64("cnt").unwrap_or(1).max(1);
                let s = r.get_i64("sum_r").unwrap_or(rating);
                (s.saturating_mul(10).saturating_add(c / 2) / c).clamp(10, 50)
            })
            .unwrap_or_else(|| rating.saturating_mul(10));
        let _ = self.timed_query(
            "/api/products/:id/reviews",
            &format!(
                "UPDATE products SET rating_tenths = {new_rating_tenths} WHERE id = {product_id}"
            ),
            ctx,
        );
        Ok(json!({
            "id": rid,
            "new_rating_tenths": new_rating_tenths,
            "queries": ctx.query_json,
        }))
    }

    fn checkout(
        &self,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let user_id = body.get("user_id").and_then(|v| v.as_i64()).unwrap_or(1);
        let items = body
            .get("items")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "missing items array".to_owned())?;
        if items.is_empty() {
            return Err("checkout requires at least one item".to_owned());
        }
        if items.len() > 200 {
            return Err("checkout exceeds maximum of 200 line items".to_owned());
        }

        // Parse and coalesce duplicate product IDs in deterministic sorted order for deadlock-free
        // batch locking (`SELECT ... WHERE id IN (...) ORDER BY id FOR UPDATE`).
        let mut requested: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
        for item in items {
            let pid = item
                .get("product_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "invalid product_id".to_owned())?;
            let qty = match item.get("qty") {
                None => 1,
                Some(v) => v
                    .as_i64()
                    .filter(|&q| (1..=MAX_DEMO_ITEM_QTY).contains(&q))
                    .ok_or_else(|| {
                        format!("item qty must be an integer between 1 and {MAX_DEMO_ITEM_QTY}")
                    })?,
            };
            let entry = requested.entry(pid).or_insert(0);
            *entry = entry
                .checked_add(qty)
                .filter(|&q| q <= MAX_DEMO_ITEM_QTY)
                .ok_or_else(|| {
                    format!("coalesced item quantity exceeds maximum ({MAX_DEMO_ITEM_QTY})")
                })?;
        }
        let id_list = requested
            .keys()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");

        self.ensure_watermarks()?;
        let mut conn = self.pool.begin()?;
        let t0 = Instant::now();
        let start_ns = now_unix_ns();

        let sel = conn.query(&format!(
            "SELECT id, stock, price_cents, category_id FROM products WHERE id IN ({id_list}) ORDER BY id FOR UPDATE"
        ));
        let sel_res = match sel {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(e);
            }
        };
        let mut by_id: std::collections::HashMap<i64, (i64, i64, i64)> =
            std::collections::HashMap::with_capacity(sel_res.rows.len());
        for row in &sel_res.rows {
            let pid = row.get_i64("id").unwrap_or(0);
            by_id.insert(
                pid,
                (
                    row.get_i64("stock").unwrap_or(0),
                    row.get_i64("price_cents").unwrap_or(0),
                    row.get_i64("category_id").unwrap_or(1),
                ),
            );
        }

        let mut total_cents = 0i64;
        let mut resolved: Vec<(i64, i64, i64, i64, i64)> = Vec::with_capacity(requested.len());
        for (pid, qty) in requested {
            let Some(&(stock, price, cid)) = by_id.get(&pid) else {
                let _ = conn.query("ROLLBACK");
                return Err(format!("product {pid} not found"));
            };
            if stock < qty {
                let _ = conn.query("ROLLBACK");
                return Err(format!("insufficient stock for product {pid}"));
            }
            let Some(line_total) = price.checked_mul(qty) else {
                let _ = conn.query("ROLLBACK");
                return Err("order line total overflow".to_owned());
            };
            let Some(next_total) = total_cents.checked_add(line_total) else {
                let _ = conn.query("ROLLBACK");
                return Err("order total overflow".to_owned());
            };
            if let Err(e) = conn.query(&format!(
                "UPDATE products SET stock = stock - {qty}, in_stock = (stock - {qty} > 0) WHERE id = {pid}"
            )) {
                let _ = conn.query("ROLLBACK");
                return Err(e);
            }
            total_cents = next_total;
            resolved.push((pid, cid, qty, price, line_total));
        }

        let order_id = self.next_order_id.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms() as i64;
        if let Err(e) = conn.query(&format!(
            "INSERT INTO orders (id, user_id, status, total_cents, week, created_at_ms) \
             VALUES ({order_id}, {user_id}, 'paid', {total_cents}, 11, {now_ms})"
        )) {
            let _ = conn.query("ROLLBACK");
            return Err(e);
        }
        let mut values_sql = Vec::with_capacity(resolved.len());
        for (pid, cid, qty, price, line_total) in &resolved {
            let item_id = self.next_item_id.fetch_add(1, Ordering::Relaxed);
            values_sql.push(format!(
                "({item_id}, {order_id}, {pid}, {cid}, {qty}, {price}, {line_total})"
            ));
        }
        if let Err(e) = conn.query(&format!(
            "INSERT INTO order_items (id, order_id, product_id, category_id, qty, unit_price_cents, line_total_cents) \
             VALUES {}",
            values_sql.join(", ")
        )) {
            let _ = conn.query("ROLLBACK");
            return Err(e);
        }
        conn.query("COMMIT")?;

        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let sql_desc =
            "BEGIN; SELECT ... FOR UPDATE; UPDATE products; INSERT orders/order_items; COMMIT";
        ctx.sql_spans.push(RecordedSpan {
            trace_id: ctx.trace_id.clone(),
            span_id: self.next_hex_id(16),
            parent_span_id: ctx.root_span_id.clone(),
            sql: sql_desc.to_owned(),
            ms,
            rows: resolved.len(),
            start_ns,
            route: "/api/checkout".to_owned(),
            ok: true,
        });
        ctx.query_json.push(json!({
            "sql": sql_desc,
            "ms": round3(ms),
            "rows": resolved.len(),
            "start_unix_ns": start_ns.to_string(),
        }));

        Ok(json!({
            "order_id": order_id,
            "status": "paid",
            "total_cents": total_cents,
            "items": resolved.len(),
            "queries": ctx.query_json,
        }))
    }

    fn analytics(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let params = parse_query_params(query_str);
        let window = params.get("window").map(String::as_str).unwrap_or("7d");
        let status_res = self.timed_query(
            "/api/dashboard",
            "SELECT status, COUNT(*) AS orders, SUM(total_cents) AS revenue_cents FROM orders GROUP BY status ORDER BY revenue_cents DESC",
            ctx,
        )?;
        let mut total_orders = 0i64;
        let mut total_revenue = 0i64;
        let mut cancelled_orders = 0i64;
        let mut pending_fulfillment = 0i64;
        let by_status: Vec<serde_json::Value> = status_res
            .rows
            .iter()
            .map(|r| {
                let st = r.get_str("status").unwrap_or("");
                let ords = r.get_i64("orders").unwrap_or(0);
                let rev = r.get_i64("revenue_cents").unwrap_or(0);
                total_orders = total_orders.saturating_add(ords);
                if st == "cancelled" {
                    cancelled_orders = cancelled_orders.saturating_add(ords);
                } else {
                    total_revenue = total_revenue.saturating_add(rev);
                }
                if st == "paid" || st == "packed" {
                    pending_fulfillment = pending_fulfillment.saturating_add(ords);
                }
                json!({
                    "status": st,
                    "orders": ords,
                    "revenue_cents": rev,
                })
            })
            .collect();
        let paid_orders = total_orders.saturating_sub(cancelled_orders).max(1);
        let aov_cents = total_revenue / paid_orders;

        let low_stock_count = self
            .timed_query(
                "/api/dashboard",
                "SELECT COUNT(*) AS c FROM products WHERE stock <= 5",
                ctx,
            )
            .ok()
            .and_then(|r| r.rows.first().and_then(|row| row.get_i64("c")))
            .unwrap_or(0);

        let cat_res = self.timed_query(
            "/api/dashboard",
            "SELECT category_id, COUNT(*) AS lines, SUM(qty) AS units, SUM(line_total_cents) AS revenue_cents \
             FROM order_items GROUP BY category_id ORDER BY revenue_cents DESC",
            ctx,
        )?;
        let cat_rev_sum: i64 = cat_res
            .rows
            .iter()
            .map(|r| r.get_i64("revenue_cents").unwrap_or(0))
            .fold(0i64, i64::saturating_add)
            .max(1);
        let top_categories: Vec<serde_json::Value> = cat_res
            .rows
            .iter()
            .map(|r| {
                let cid = r.get_i64("category_id").unwrap_or(1);
                let rev = r.get_i64("revenue_cents").unwrap_or(0);
                json!({
                    "category_id": cid,
                    "name": category_by_id(cid).map_or("Catalog", |c| c.name),
                    "units": r.get_i64("units").unwrap_or(0),
                    "revenue_cents": rev,
                    "lines": r.get_i64("lines").unwrap_or(0),
                    "share_pct": round2((rev as f64 / cat_rev_sum as f64) * 100.0),
                })
            })
            .collect();

        let top_res = self.timed_query(
            "/api/dashboard",
            "SELECT p.id, p.sku, p.name, p.category_id, p.brand, p.price_cents, p.stock, \
             SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS revenue_cents \
             FROM order_items oi JOIN products p ON p.id = oi.product_id \
             GROUP BY p.id, p.sku, p.name, p.category_id, p.brand, p.price_cents, p.stock \
             ORDER BY revenue_cents DESC LIMIT 10",
            ctx,
        )?;
        let top_products: Vec<serde_json::Value> = top_res
            .rows
            .iter()
            .map(|r| {
                let cid = r.get_i64("category_id").unwrap_or(1);
                let units = r.get_i64("units").unwrap_or(0);
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "sku": r.get_str("sku").unwrap_or(""),
                    "name": r.get_str("name").unwrap_or(""),
                    "category_id": cid,
                    "category_name": category_by_id(cid).map_or("Catalog", |c| c.name),
                    "brand": r.get_str("brand").unwrap_or(""),
                    "price_cents": r.get_i64("price_cents").unwrap_or(0),
                    "stock": r.get_i64("stock").unwrap_or(0),
                    "units": units,
                    "units_sold": units,
                    "revenue_cents": r.get_i64("revenue_cents").unwrap_or(0),
                })
            })
            .collect();

        Ok(json!({
            "window": window,
            "kpis": {
                "revenue_cents": total_revenue,
                "prev_revenue_cents": total_revenue,
                "revenue_delta_pct": 0.0,
                "orders": total_orders,
                "prev_orders": total_orders,
                "orders_delta_pct": 0.0,
                "cancelled_orders": cancelled_orders,
                "aov_cents": aov_cents,
                "prev_aov_cents": aov_cents,
                "aov_delta_pct": 0.0,
                "online_sessions": 1,
                "online_users": 1,
                "events_5m": 0,
                "conversion_pct": 0.0,
                "tracked_sessions": 1,
                "pending_fulfillment": pending_fulfillment,
                "low_stock_count": low_stock_count,
            },
            "series": [],
            "top_categories": top_categories,
            "top_products": top_products,
            "funnel": [],
            "active_pages": [],
            "by_status": by_status,
            "queries": ctx.query_json,
        }))
    }

    fn list_customers(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let params = parse_query_params(query_str);
        let (limit, page, offset) = parse_pagination(&params, 25, 100, false)?;

        let res = self.timed_query(
            "/api/customers",
            &format!(
                "SELECT u.id, u.name, u.email, u.city, u.signup_week, \
                 p.role, p.status, p.loyalty_tier, p.country \
                 FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id \
                 ORDER BY u.id ASC LIMIT {limit} OFFSET {offset}"
            ),
            ctx,
        )?;
        let total = self
            .timed_query("/api/customers", "SELECT COUNT(*) AS c FROM users", ctx)
            .ok()
            .and_then(|r| r.rows.first().and_then(|row| row.get_i64("c")))
            .unwrap_or(res.rows.len() as i64);

        let customers: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "name": r.get_str("name").unwrap_or(""),
                    "email": r.get_str("email").unwrap_or(""),
                    "city": r.get_str("city").unwrap_or(""),
                    "country": r.get_str("country").unwrap_or("CZ"),
                    "signup_week": r.get_i64("signup_week").unwrap_or(1),
                    "role": r.get_str("role").unwrap_or("customer"),
                    "status": r.get_str("status").unwrap_or("active"),
                    "loyalty_tier": r.get_str("loyalty_tier").unwrap_or("silver"),
                    "order_count": 0,
                    "lifetime_spend_cents": 0,
                })
            })
            .collect();
        let has_more = offset.saturating_add(customers.len()) < usize::try_from(total).unwrap_or(0);
        Ok(json!({
            "customers": customers,
            "users": customers,
            "total": total,
            "limit": limit,
            "has_more": has_more,
            "has_prev": page > 1,
            "next_cursor": has_more.then(|| page.saturating_add(1).to_string()),
            "prev_cursor": (page > 1).then(|| (page - 1).to_string()),
            "queries": ctx.query_json,
        }))
    }

    fn get_customer(
        &self,
        id: i64,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let res = self.timed_query(
            "/api/customers/:id",
            &format!(
                "SELECT u.id, u.name, u.email, u.city, u.signup_week, \
                 p.role, p.status, p.loyalty_tier, p.address, p.country \
                 FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id \
                 WHERE u.id = {id} LIMIT 1"
            ),
            ctx,
        )?;
        let Some(r) = res.rows.first() else {
            return Err("customer not found".to_owned());
        };
        let orders_res = self.timed_query(
            "/api/customers/:id",
            &format!(
                "SELECT id, status, total_cents, week, created_at_ms FROM orders WHERE user_id = {id} ORDER BY id DESC LIMIT 20"
            ),
            ctx,
        )?;
        let mut active_orders = 0i64;
        let mut cancelled_orders = 0i64;
        let mut total_spend_cents = 0i64;
        let mut last_order_ms = 0i64;
        let orders: Vec<serde_json::Value> = orders_res
            .rows
            .iter()
            .map(|o| {
                let st = o.get_str("status").unwrap_or("paid");
                let tot = o.get_i64("total_cents").unwrap_or(0);
                let ts = o.get_i64("created_at_ms").unwrap_or(0);
                if st == "cancelled" {
                    cancelled_orders = cancelled_orders.saturating_add(1);
                } else {
                    active_orders = active_orders.saturating_add(1);
                    total_spend_cents = total_spend_cents.saturating_add(tot);
                }
                if ts > last_order_ms {
                    last_order_ms = ts;
                }
                json!({
                    "id": o.get_i64("id").unwrap_or(0),
                    "status": st,
                    "total_cents": tot,
                    "week": o.get_i64("week").unwrap_or(1),
                    "created_at_ms": ts,
                    "items": [],
                })
            })
            .collect();
        let total_orders = active_orders.saturating_add(cancelled_orders);
        let aov_cents = if active_orders > 0 {
            total_spend_cents / active_orders
        } else {
            0
        };
        Ok(json!({
            "customer": {
                "id": r.get_i64("id").unwrap_or(id),
                "name": r.get_str("name").unwrap_or(""),
                "email": r.get_str("email").unwrap_or(""),
                "city": r.get_str("city").unwrap_or(""),
                "country": r.get_str("country").unwrap_or("CZ"),
                "address": r.get_str("address").unwrap_or(""),
                "signup_week": r.get_i64("signup_week").unwrap_or(1),
                "role": r.get_str("role").unwrap_or("customer"),
                "status": r.get_str("status").unwrap_or("active"),
                "loyalty_tier": r.get_str("loyalty_tier").unwrap_or("silver"),
            },
            "stats": {
                "active_orders": active_orders,
                "cancelled_orders": cancelled_orders,
                "total_orders": total_orders,
                "total_spend_cents": total_spend_cents,
                "aov_cents": aov_cents,
                "last_order_ms": last_order_ms,
                "events_count": 0,
            },
            "orders": orders,
            "events": [],
            "queries": ctx.query_json,
        }))
    }

    fn run_readonly_sql(
        &self,
        sql: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err("SQL statement cannot be empty".to_owned());
        }
        if trimmed.len() > MAX_EXPLORER_SQL_BYTES {
            return Err(format!(
                "SQL query exceeds maximum explorer length ({MAX_EXPLORER_SQL_BYTES} bytes)"
            ));
        }

        // Execute strictly over the dedicated read-only pool via Extended Query with
        // `max_rows = EXPLORER_MAX_ROWS + 1` (201):
        // - Extended Query `Parse` rejects multi-statement strings (`SELECT 1; ...`) with `42601`.
        // - `readonly_pool` enforces engine read-only semantics (`25006` / `42501`), `5s` timeout,
        //   and `DISCARD ALL` / `ROLLBACK` on return.
        // - `Execute(201)` streams at most 201 rows without materializing large tables.
        let fetch_limit = i32::try_from(EXPLORER_MAX_ROWS + 1).unwrap_or(201);
        let start_ns = now_unix_ns();
        let t0 = Instant::now();
        let raw_res = self
            .readonly_pool
            .query_extended_bounded(trimmed, &[], fetch_limit);
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let valid_res = match raw_res {
            Ok(r) if r.empty_query || r.no_data => Err(
                "read-only SQL explorer requires a single row-returning query (SELECT, WITH, VALUES, TABLE, EXPLAIN, or SHOW)"
                    .to_owned(),
            ),
            Ok(r) => Ok(r),
            Err(e) => Err(e),
        };
        let (returned_rows, ok) = match &valid_res {
            Ok(r) => (r.rows.len().min(EXPLORER_MAX_ROWS), true),
            Err(_) => (0, false),
        };
        ctx.sql_spans.push(RecordedSpan {
            trace_id: ctx.trace_id.clone(),
            span_id: self.next_hex_id(16),
            parent_span_id: ctx.root_span_id.clone(),
            sql: trimmed.to_owned(),
            ms,
            rows: returned_rows,
            start_ns,
            route: "/api/sql".to_owned(),
            ok,
        });
        ctx.query_json.push(json!({
            "sql": trimmed,
            "ms": round3(ms),
            "rows": returned_rows,
            "start_unix_ns": start_ns.to_string(),
        }));

        let res = valid_res?;
        let truncated = res.suspended || res.rows.len() > EXPLORER_MAX_ROWS;
        let rows: Vec<Vec<serde_json::Value>> = res
            .rows
            .iter()
            .take(EXPLORER_MAX_ROWS)
            .map(|r| {
                (0..r.columns().len())
                    .map(|i| match r.col(i) {
                        Some(v) => serde_json::Value::String(v.to_owned()),
                        None => serde_json::Value::Null,
                    })
                    .collect()
            })
            .collect();
        let row_count = rows.len();
        Ok(json!({
            "columns": *res.columns,
            "rows": rows,
            "row_count": row_count,
            "total_rows": row_count,
            "truncated": truncated,
            "queries": ctx.query_json,
        }))
    }

    fn scrape_engine_metrics(&self) -> crate::otel_pg::ScrapedMetrics {
        let Some(url) = self.metrics_url.as_deref() else {
            return crate::otel_pg::ScrapedMetrics::default();
        };
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .new_agent();
        let body = agent
            .get(url)
            .call()
            .ok()
            .and_then(|mut resp| resp.body_mut().read_to_string().ok());
        match body {
            Some(text) => {
                let bytes = text.len();
                let mut metrics = HashMap::new();
                let mut memory_source = "unknown".to_owned();
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if let Some(rest) = trimmed.strip_prefix("rizzdb_runtime_info{")
                        && let Some(ms) = rest.split("memory_source=\"").nth(1)
                        && let Some(val) = ms.split('"').next()
                    {
                        memory_source = val.to_owned();
                    }
                    if let Some((k, v)) = trimmed.split_once(' ') {
                        if k.contains('{') {
                            continue;
                        }
                        if let Ok(num) = v.trim().parse::<f64>() {
                            metrics.insert(k.to_owned(), num);
                        }
                    }
                }
                crate::otel_pg::ScrapedMetrics {
                    metrics,
                    memory_source,
                    reachable: true,
                    bytes,
                }
            }
            None => crate::otel_pg::ScrapedMetrics::default(),
        }
    }

    fn otel_overview(&self, query_str: &str) -> Result<serde_json::Value, String> {
        let scraped = self.scrape_engine_metrics();
        self.otel.overview(query_str, &scraped)
    }

    fn otel_traces(&self, query_str: &str) -> Result<serde_json::Value, String> {
        self.otel.list_traces(query_str)
    }

    fn otel_trace_detail(&self, trace_id: &str) -> Result<serde_json::Value, String> {
        self.otel.get_trace(trace_id)
    }

    fn otel_logs(&self, query_str: &str) -> Result<serde_json::Value, String> {
        self.otel.query_logs(query_str)
    }

    fn otel_metrics(&self, query_str: &str) -> Result<serde_json::Value, String> {
        self.otel.query_metrics(query_str)
    }

    fn otel_retention(&self, body: &[u8]) -> Result<serde_json::Value, String> {
        let parsed = if body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice::<serde_json::Value>(body)
                .map_err(|e| format!("invalid JSON: {e}"))?
        };
        let cutoff_ns = parsed
            .get("cutoff_ns")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or_else(|| {
                let secs = parsed
                    .get("retention_secs")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or_else(|| i64::try_from(self.otel.retention_secs()).unwrap_or(86_400));
                crate::otel_pg::now_unix_ns().saturating_sub(secs.saturating_mul(1_000_000_000))
            });
        let rep = self.otel.enforce_retention(cutoff_ns)?;
        Ok(json!({
            "cutoff_ns": rep.cutoff_ns,
            "deleted_spans": rep.deleted_spans,
            "deleted_logs": rep.deleted_logs,
            "deleted_metrics": rep.deleted_metrics,
        }))
    }

    fn get_cart(
        &self,
        user_id: i64,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let sql = format!(
            "SELECT c.id, c.product_id, c.qty, p.sku, p.name, p.brand, p.price_cents, p.stock \
             FROM cart_items c JOIN products p ON p.id = c.product_id \
             WHERE c.user_id = {user_id} ORDER BY c.id ASC"
        );
        let res = self.timed_query("/api/cart", &sql, ctx)?;
        let items: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("product_id").unwrap_or(0),
                    "cart_item_id": r.get_i64("id").unwrap_or(0),
                    "product_id": r.get_i64("product_id").unwrap_or(0),
                    "sku": r.get_str("sku").unwrap_or(""),
                    "qty": r.get_i64("qty").unwrap_or(1),
                    "name": r.get_str("name").unwrap_or(""),
                    "brand": r.get_str("brand").unwrap_or(""),
                    "price_cents": r.get_i64("price_cents").unwrap_or(0),
                    "stock": r.get_i64("stock").unwrap_or(0),
                })
            })
            .collect();
        Ok(json!({ "items": items, "queries": ctx.query_json }))
    }

    fn upsert_cart_item(
        &self,
        user_id: i64,
        product_id: i64,
        qty: i64,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        if !(0..=MAX_DEMO_ITEM_QTY).contains(&qty) {
            return Err(format!(
                "cart item qty must be between 0 and {MAX_DEMO_ITEM_QTY}"
            ));
        }
        let _ = self.timed_query(
            "/api/cart",
            &format!(
                "DELETE FROM cart_items WHERE user_id = {user_id} AND product_id = {product_id}"
            ),
            ctx,
        )?;
        if qty > 0 {
            self.ensure_watermarks()?;
            let cid = self.next_cart_id.fetch_add(1, Ordering::Relaxed);
            let now_ms = now_unix_ms() as i64;
            let _ = self.timed_query(
                "/api/cart",
                &format!(
                    "INSERT INTO cart_items (id, user_id, product_id, qty, updated_at_ms) \
                     VALUES ({cid}, {user_id}, {product_id}, {qty}, {now_ms})"
                ),
                ctx,
            )?;
        }
        self.get_cart(user_id, ctx)
    }

    fn patch_product(
        &self,
        id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let mut sets = Vec::new();
        if let Some(price) = body.get("price_cents").and_then(|v| v.as_i64()) {
            if price > 1_000_000_000 {
                return Err("price_cents exceeds maximum allowed value".to_owned());
            }
            sets.push(format!("price_cents = {}", price.max(100)));
        }
        if let Some(stock) = body.get("stock").and_then(|v| v.as_i64()) {
            if stock > 1_000_000_000 {
                return Err("stock exceeds maximum allowed value".to_owned());
            }
            let s = stock.max(0);
            sets.push(format!("stock = {s}"));
            sets.push(format!(
                "in_stock = {}",
                if s > 0 { "TRUE" } else { "FALSE" }
            ));
        } else if let Some(delta) = body.get("stock_delta").and_then(|v| v.as_i64())
            && delta != 0
        {
            if !(-1_000_000..=1_000_000).contains(&delta) {
                return Err("stock_delta out of bounds (-1000000..=1000000)".to_owned());
            }
            sets.push(format!("stock = stock + ({delta})"));
            sets.push(format!("in_stock = (stock + ({delta}) > 0)"));
        }
        if let Some(brand) = body.get("brand").and_then(|v| v.as_str()) {
            let b = brand.trim();
            if !b.is_empty() {
                sets.push(format!("brand = '{}'", sql_escape(b)));
            }
        }
        if let Some(color) = body.get("color").and_then(|v| v.as_str()) {
            let c = color.trim();
            if !c.is_empty() {
                sets.push(format!("color = '{}'", sql_escape(c)));
            }
        }
        if let Some(w) = body.get("warranty_months").and_then(|v| v.as_i64()) {
            if w > 1_200 {
                return Err("warranty_months exceeds maximum allowed value".to_owned());
            }
            sets.push(format!("warranty_months = {}", w.max(6)));
        }
        if let Some(name) = body.get("name").and_then(|v| v.as_str()) {
            let n = name.trim();
            if !n.is_empty() {
                sets.push(format!("name = '{}'", sql_escape(n)));
            }
        }
        if sets.is_empty() {
            return Err("no updatable fields provided".to_owned());
        }
        self.timed_query(
            "/api/products/:id",
            &format!("UPDATE products SET {} WHERE id = {id}", sets.join(", ")),
            ctx,
        )?;
        self.get_product(id, true, ctx)
    }

    fn patch_customer(
        &self,
        id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let mut sets = Vec::new();
        if let Some(role) = body.get("role").and_then(|v| v.as_str()) {
            sets.push(format!("role = '{}'", sql_escape(role.trim())));
        }
        if let Some(status) = body.get("status").and_then(|v| v.as_str()) {
            sets.push(format!("status = '{}'", sql_escape(status.trim())));
        }
        if let Some(tier) = body.get("loyalty_tier").and_then(|v| v.as_str()) {
            sets.push(format!("loyalty_tier = '{}'", sql_escape(tier.trim())));
        }
        if sets.is_empty() {
            return Err("no updatable fields provided".to_owned());
        }
        self.timed_query(
            "/api/customers/:id",
            &format!(
                "UPDATE user_profiles SET {} WHERE user_id = {id}",
                sets.join(", ")
            ),
            ctx,
        )?;
        self.get_customer(id, ctx)
    }

    fn transition_order(
        &self,
        id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, (u16, String)> {
        let to_status = body
            .get("to_status")
            .or_else(|| body.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if to_status.is_empty() {
            return Err((400, "missing to_status".to_owned()));
        }
        if to_status == "cancelled" {
            return Err((
                400,
                "use POST /api/orders/:id/cancel to cancel an order".to_owned(),
            ));
        }
        if !matches!(
            to_status.as_str(),
            "pending" | "paid" | "processing" | "packed" | "shipped" | "delivered" | "returned"
        ) {
            return Err((400, format!("invalid order status '{to_status}'")));
        }
        let mut conn = self.pool.begin().map_err(classify_tx_err)?;
        let status_res = match conn.query(&format!(
            "SELECT status FROM orders WHERE id = {id} FOR UPDATE"
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
        };
        let Some(order_row) = status_res.rows.first() else {
            let _ = conn.query("ROLLBACK");
            return Err((404, format!("order {id} not found")));
        };
        let current_status = order_row
            .get_str("status")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !is_valid_order_transition(&current_status, &to_status) {
            let _ = conn.query("ROLLBACK");
            return Err((
                409,
                format!("order {id} cannot transition from '{current_status}' to '{to_status}'"),
            ));
        }
        let upd = match conn.query(&format!(
            "UPDATE orders SET status = '{}' WHERE id = {id} AND status = '{}'",
            sql_escape(&to_status),
            sql_escape(&current_status),
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
        };
        if upd.tag.trim() != "UPDATE 1" {
            let _ = conn.query("ROLLBACK");
            return Err((
                409,
                format!("order {id} status changed concurrently during transition"),
            ));
        }
        if let Err(e) = conn.query("COMMIT") {
            let _ = conn.query("ROLLBACK");
            return Err(classify_tx_err(e));
        }
        Ok(json!({ "order_id": id, "status": to_status, "queries": ctx.query_json }))
    }

    fn cancel_order(
        &self,
        id: i64,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, (u16, String)> {
        let mut conn = self.pool.begin().map_err(classify_tx_err)?;
        let status_res = match conn.query(&format!(
            "SELECT status FROM orders WHERE id = {id} FOR UPDATE"
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
        };
        let Some(order_row) = status_res.rows.first() else {
            let _ = conn.query("ROLLBACK");
            return Err((404, format!("order {id} not found")));
        };
        let current_status = order_row
            .get_str("status")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !is_cancellable_order_status(&current_status) {
            let _ = conn.query("ROLLBACK");
            return Err((
                409,
                format!("order {id} cannot be cancelled from status '{current_status}'"),
            ));
        }
        let items_res = match conn.query(&format!(
            "SELECT product_id, qty FROM order_items WHERE order_id = {id} ORDER BY product_id"
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
        };
        let mut to_restore: std::collections::BTreeMap<i64, i64> =
            std::collections::BTreeMap::new();
        for row in &items_res.rows {
            let pid = row.get_i64("product_id").unwrap_or(0);
            let qty = row.get_i64("qty").unwrap_or(0);
            if pid > 0 && qty > 0 {
                let entry = to_restore.entry(pid).or_insert(0);
                *entry = match entry.checked_add(qty) {
                    Some(sum) => sum,
                    None => {
                        let _ = conn.query("ROLLBACK");
                        return Err((400, "restored quantity overflow".to_owned()));
                    }
                };
            }
        }
        if !to_restore.is_empty() {
            let id_list = to_restore
                .keys()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let prod_res = match conn.query(&format!(
                "SELECT id, stock FROM products WHERE id IN ({id_list}) ORDER BY id FOR UPDATE"
            )) {
                Ok(r) => r,
                Err(e) => {
                    let _ = conn.query("ROLLBACK");
                    return Err(classify_tx_err(e));
                }
            };
            for row in &prod_res.rows {
                let pid = row.get_i64("id").unwrap_or(0);
                let cur_stock = row.get_i64("stock").unwrap_or(0);
                if let Some(&qty) = to_restore.get(&pid)
                    && cur_stock.checked_add(qty).is_none()
                {
                    let _ = conn.query("ROLLBACK");
                    return Err((409, format!("stock overflow restoring product {pid}")));
                }
            }
        }
        let upd = match conn.query(&format!(
            "UPDATE orders SET status = 'cancelled' WHERE id = {id} AND status = '{}'",
            sql_escape(&current_status),
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
        };
        if upd.tag.trim() != "UPDATE 1" {
            let _ = conn.query("ROLLBACK");
            return Err((
                409,
                format!("order {id} status changed concurrently during cancellation"),
            ));
        }
        let mut restored = 0i64;
        for (pid, qty) in to_restore {
            if let Err(e) = conn.query(&format!(
                "UPDATE products SET stock = stock + {qty}, in_stock = (stock + {qty} > 0) WHERE id = {pid}"
            )) {
                let _ = conn.query("ROLLBACK");
                return Err(classify_tx_err(e));
            }
            restored = restored.saturating_add(qty);
        }
        if let Err(e) = conn.query("COMMIT") {
            let _ = conn.query("ROLLBACK");
            return Err(classify_tx_err(e));
        }
        Ok(json!({
            "order_id": id,
            "status": "cancelled",
            "stock_restored_units": restored,
            "queries": ctx.query_json,
        }))
    }

    fn moderate_review(
        &self,
        id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let status = body
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("published")
            .trim();
        self.timed_query(
            "/api/reviews/:id/moderate",
            &format!(
                "UPDATE reviews SET status = '{}' WHERE id = {id}",
                sql_escape(status)
            ),
            ctx,
        )?;
        Ok(json!({ "id": id, "status": status, "queries": ctx.query_json }))
    }

    fn admin_inventory(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let qs = parse_query_params(query_str);
        let low_stock = matches!(qs.get("low_stock").map(String::as_str), Some("true" | "1"));
        let q = qs
            .get("q")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let limit = qs
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(25)
            .clamp(1, 200);
        let mov_limit = qs
            .get("mov_limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(25)
            .clamp(1, 200);

        let wh_res = self.timed_query(
            "/api/inventory",
            "SELECT id, code, name, city, country FROM warehouses ORDER BY id",
            ctx,
        )?;
        let warehouses: Vec<serde_json::Value> = wh_res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "code": r.get_str("code").unwrap_or(""),
                    "name": r.get_str("name").unwrap_or(""),
                    "city": r.get_str("city").unwrap_or(""),
                    "country": r.get_str("country").unwrap_or(""),
                })
            })
            .collect();

        let mut conds = Vec::new();
        if low_stock {
            conds.push("stock <= 10".to_owned());
        }
        if let Some(term) = q {
            let esc = sql_escape(&term);
            conds.push(format!("(fts_match('{esc}') OR sku = '{esc}')"));
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let stock_res = self.timed_query(
            "/api/inventory",
            &format!(
                "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
                 FROM products {where_sql} ORDER BY stock ASC, id ASC LIMIT {limit}"
            ),
            ctx,
        )?;
        let items: Vec<serde_json::Value> = stock_res.rows.iter().map(product_row_json).collect();

        let wh_filter = qs
            .get("warehouse_id")
            .and_then(|s| s.parse::<i64>().ok())
            .map(|w| format!("WHERE warehouse_id = {w}"))
            .unwrap_or_default();
        let mov_res = self.timed_query(
            "/api/inventory",
            &format!(
                "SELECT id, product_id, warehouse_id, delta_qty, reason, ref_order_id, created_at_ms \
                 FROM inventory_movements {wh_filter} ORDER BY created_at_ms DESC, id DESC LIMIT {mov_limit}"
            ),
            ctx,
        )?;
        let movements: Vec<serde_json::Value> = mov_res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "product_id": r.get_i64("product_id").unwrap_or(0),
                    "warehouse_id": r.get_i64("warehouse_id").unwrap_or(0),
                    "delta_qty": r.get_i64("delta_qty").unwrap_or(0),
                    "reason": r.get_str("reason").unwrap_or(""),
                    "ref_order_id": r.get_i64("ref_order_id").unwrap_or(0),
                    "created_at_ms": r.get_i64("created_at_ms").unwrap_or(0),
                })
            })
            .collect();

        Ok(json!({
            "warehouses": warehouses,
            "items": items,
            "movements": movements,
            "queries": ctx.query_json,
        }))
    }

    fn admin_adjust_inventory(
        &self,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, (u16, String)> {
        self.ensure_watermarks().map_err(|e| (500, e))?;
        let Some(product_id) = body.get("product_id").and_then(serde_json::Value::as_i64) else {
            return Err((400, "missing integer 'product_id'".to_owned()));
        };
        let warehouse_id = body
            .get("warehouse_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(1);
        let Some(delta_qty) = body.get("delta_qty").and_then(serde_json::Value::as_i64) else {
            return Err((400, "missing integer 'delta_qty'".to_owned()));
        };
        let reason = body
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("manual_adjustment")
            .trim();
        if reason.len() > 200 {
            return Err((
                400,
                "inventory adjustment reason exceeds length limit".to_owned(),
            ));
        }

        let mut conn = self.pool.get().map_err(|e| (500, e))?;
        conn.query("BEGIN").map_err(|e| (500, e))?;
        let cur = match conn.query(&format!(
            "SELECT stock FROM products WHERE id = {product_id}"
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                return Err((500, e));
            }
        };
        let Some(old_stock) = cur.rows.first().and_then(|r| r.get_i64("stock")) else {
            let _ = conn.query("ROLLBACK");
            return Err((404, format!("product {product_id} not found")));
        };
        let Some(new_stock) = old_stock.checked_add(delta_qty) else {
            let _ = conn.query("ROLLBACK");
            return Err((400, "inventory stock adjustment overflow".to_owned()));
        };
        if new_stock < 0 {
            let _ = conn.query("ROLLBACK");
            return Err((
                409,
                format!("cannot adjust stock below zero (current={old_stock}, delta={delta_qty})"),
            ));
        }
        let in_stock_sql = if new_stock > 0 { "TRUE" } else { "FALSE" };
        if let Err(e) = conn.query(&format!(
            "UPDATE products SET stock = {new_stock}, in_stock = {in_stock_sql} WHERE id = {product_id}"
        )) {
            let _ = conn.query("ROLLBACK");
            return Err((500, e));
        }
        let mov_id = self.next_movement_id.fetch_add(1, Ordering::Relaxed);
        let now = now_unix_ms() as i64;
        if let Err(e) = conn.query(&format!(
            "INSERT INTO inventory_movements (id, product_id, warehouse_id, delta_qty, reason, ref_order_id, created_at_ms) \
             VALUES ({mov_id}, {product_id}, {warehouse_id}, {delta_qty}, '{}', 0, {now})",
            sql_escape(reason)
        )) {
            let _ = conn.query("ROLLBACK");
            return Err((500, e));
        }
        conn.query("COMMIT").map_err(|e| (500, e))?;
        Ok(json!({
            "product_id": product_id,
            "warehouse_id": warehouse_id,
            "old_stock": old_stock,
            "new_stock": new_stock,
            "delta_qty": delta_qty,
            "movement_id": mov_id,
            "queries": ctx.query_json,
        }))
    }

    fn admin_list_shipments(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let qs = parse_query_params(query_str);
        let limit = qs
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(25)
            .clamp(1, 200);
        let mut conds = Vec::new();
        if let Some(st) = qs.get("status").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            conds.push(format!("status = '{}'", sql_escape(st)));
        }
        if let Some(c) = qs
            .get("carrier")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            conds.push(format!("carrier = '{}'", sql_escape(c)));
        }
        if let Some(wh) = qs.get("warehouse_id").and_then(|s| s.parse::<i64>().ok()) {
            conds.push(format!("warehouse_id = {wh}"));
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let res = self.timed_query(
            "/api/shipments",
            &format!(
                "SELECT id, order_id, warehouse_id, carrier, tracking_no, status, shipped_at_ms, delivered_at_ms, updated_at_ms \
                 FROM shipments {where_sql} ORDER BY updated_at_ms DESC, id DESC LIMIT {limit}"
            ),
            ctx,
        )?;
        let shipments: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "order_id": r.get_i64("order_id").unwrap_or(0),
                    "warehouse_id": r.get_i64("warehouse_id").unwrap_or(0),
                    "carrier": r.get_str("carrier").unwrap_or(""),
                    "tracking_no": r.get_str("tracking_no").unwrap_or(""),
                    "status": r.get_str("status").unwrap_or(""),
                    "shipped_at_ms": r.get_i64("shipped_at_ms").unwrap_or(0),
                    "delivered_at_ms": r.get_i64("delivered_at_ms").unwrap_or(0),
                    "updated_at_ms": r.get_i64("updated_at_ms").unwrap_or(0),
                })
            })
            .collect();
        Ok(json!({ "shipments": shipments, "items": shipments, "queries": ctx.query_json }))
    }

    fn admin_update_shipment(
        &self,
        id: i64,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        self.ensure_watermarks()?;
        let Some(status) = body.get("status").and_then(serde_json::Value::as_str) else {
            return Err("missing string 'status'".to_owned());
        };
        let actor = body
            .get("actor")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("logistics");
        let note = body
            .get("note")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if status.len() > 32 || actor.len() > 64 || note.len() > 512 {
            return Err("shipment update field exceeds length limit".to_owned());
        }
        let existing = self.timed_query(
            "/api/shipments/:id/status",
            &format!("SELECT order_id, status FROM shipments WHERE id = {id}"),
            ctx,
        )?;
        let Some(row) = existing.rows.first() else {
            return Err(format!("shipment {id} not found"));
        };
        let order_id = row.get_i64("order_id").unwrap_or(0);
        let prev_status = row.get_str("status").unwrap_or("").to_owned();
        let now = now_unix_ms() as i64;
        let delivered_sql = if status == "delivered" {
            format!(", delivered_at_ms = {now}")
        } else {
            String::new()
        };
        self.timed_query(
            "/api/shipments/:id/status",
            &format!(
                "UPDATE shipments SET status = '{}', updated_at_ms = {now}{delivered_sql} WHERE id = {id}",
                sql_escape(status)
            ),
            ctx,
        )?;
        let ev_id = self.next_order_event_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.timed_query(
            "/api/shipments/:id/status",
            &format!(
                "INSERT INTO order_events (id, order_id, from_status, to_status, actor, note, created_at_ms) \
                 VALUES ({ev_id}, {order_id}, '{}', '{}', '{}', '{}', {now})",
                sql_escape(&prev_status),
                sql_escape(status),
                sql_escape(actor),
                sql_escape(note),
            ),
            ctx,
        );
        Ok(json!({
            "id": id,
            "order_id": order_id,
            "status": status,
            "updated_at_ms": now,
            "queries": ctx.query_json,
        }))
    }

    fn admin_list_reviews(
        &self,
        query_str: &str,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let qs = parse_query_params(query_str);
        let limit = qs
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(25)
            .clamp(1, 200);
        let mut conds = Vec::new();
        if let Some(st) = qs.get("status").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            conds.push(format!("status = '{}'", sql_escape(st)));
        }
        if let Some(min_r) = qs.get("min_rating").and_then(|s| s.parse::<i64>().ok()) {
            conds.push(format!("rating >= {min_r}"));
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let res = self.timed_query(
            "/api/reviews",
            &format!(
                "SELECT id, product_id, user_id, rating, title, body, verified_purchase, status, created_at_ms \
                 FROM reviews {where_sql} ORDER BY created_at_ms DESC, id DESC LIMIT {limit}"
            ),
            ctx,
        )?;
        let reviews: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "product_id": r.get_i64("product_id").unwrap_or(0),
                    "user_id": r.get_i64("user_id").unwrap_or(0),
                    "rating": r.get_i64("rating").unwrap_or(0),
                    "title": r.get_str("title").unwrap_or(""),
                    "body": r.get_str("body").unwrap_or(""),
                    "verified_purchase": r.get_bool("verified_purchase").unwrap_or(false),
                    "status": r.get_str("status").unwrap_or("published"),
                    "created_at_ms": r.get_i64("created_at_ms").unwrap_or(0),
                })
            })
            .collect();
        Ok(json!({ "reviews": reviews, "items": reviews, "queries": ctx.query_json }))
    }

    fn track_product_event(
        &self,
        body: &serde_json::Value,
        ctx: &mut RequestTraceCtx,
    ) -> Result<serde_json::Value, String> {
        let Some(event_type) = body.get("event_type").and_then(serde_json::Value::as_str) else {
            return Err("missing string 'event_type'".to_owned());
        };
        let session_id = body
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("anon");
        let user_id = body
            .get("user_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(42);
        let page_path = body
            .get("page_path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("/")
            .trim();
        let category_id = body
            .get("category_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let product_id = body
            .get("product_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let order_id = body
            .get("order_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let detail_json = body
            .get("detail")
            .map(ToString::to_string)
            .unwrap_or_else(|| "{}".to_owned());
        if event_type.len() > 64
            || session_id.len() > 128
            || page_path.len() > 256
            || detail_json.len() > 4096
        {
            return Err("event payload exceeds length limit".to_owned());
        }
        if !is_safe_relative_path(page_path) {
            return Err(
                "invalid page_path: must be a safe relative path starting with '/'".to_owned(),
            );
        }
        self.ensure_watermarks()?;
        let ev_id = self.next_prod_event_id.fetch_add(1, Ordering::Relaxed);
        let now = now_unix_ms() as i64;
        self.timed_query(
            "/api/events/track",
            &format!(
                "INSERT INTO product_events (id, session_id, user_id, event_type, page_path, category_id, product_id, order_id, detail_json, created_at_ms) \
                 VALUES ({ev_id}, '{}', {user_id}, '{}', '{}', {category_id}, {product_id}, {order_id}, '{}', {now})",
                sql_escape(session_id),
                sql_escape(event_type),
                sql_escape(page_path),
                sql_escape(&detail_json),
            ),
            ctx,
        )?;
        Ok(json!({ "ok": true, "id": ev_id }))
    }
}

struct RequestTraceCtx {
    trace_id: String,
    root_span_id: String,
    sql_spans: Vec<RecordedSpan>,
    query_json: Vec<serde_json::Value>,
}

/// Validates that a tracked `page_path` is a safe same-origin relative path (starts with `'/'`,
/// not `"//"`, no backslashes, whitespace, or ASCII control characters, and `<= 256` bytes),
/// blocking stored `javascript:` / `data:` / protocol-relative URL injection.
pub(crate) fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && path.bytes().all(|b| {
            (0x21..=0x7e).contains(&b) && b != b'"' && b != b'\'' && b != b'<' && b != b'>'
        })
}

fn admin_token_authorized(req: &HttpRequest, expected: Option<&str>) -> bool {
    let Some(expected) = expected.filter(|s| !s.is_empty()) else {
        return true;
    };
    let provided = req.header("x-admin-token").or_else(|| {
        req.header("authorization").and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
    });
    let Some(provided) = provided else {
        return false;
    };
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn forbidden_admin_resp() -> HttpResponse {
    HttpResponse::json(
        403,
        "Forbidden",
        json!({
            "error": "admin write endpoint requires authorization (X-Admin-Token or Authorization: Bearer matching RIZZDB_ADMIN_TOKEN)"
        })
        .to_string(),
    )
}

fn memory_json() -> serde_json::Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kib = |key: &str| {
        status.lines().find_map(|l| {
            l.strip_prefix(key)?
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse::<u64>()
                .ok()
                .map(|v| v * 1024)
        })
    };
    let started = STARTED_UNIX_NS.get().copied().unwrap_or(0);
    json!({
        "mode": "pgwire",
        "rss_bytes": kib("VmRSS:"),
        "peak_rss_bytes": kib("VmHWM:"),
        "instance": format!("{}-{started}", std::process::id()),
        "open_ms": OPEN_MS.get().copied(),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
    })
}

/// Running stateless `demo-shop` HTTP server connected to `rizzdb-server` over `pgwire`.
pub struct PgDemoHttpServer {
    inner: HttpServer,
}

impl PgDemoHttpServer {
    /// Binds and starts the stateless `demo-shop` HTTP server on `addr`, honoring optional
    /// `RIZZDB_ADMIN_TOKEN` from the environment.
    pub fn bind_with_assets(
        addr: &str,
        app: Arc<PgShopApp>,
        assets_dir: PathBuf,
    ) -> io::Result<Self> {
        let admin_token = std::env::var("RIZZDB_ADMIN_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        Self::bind_with_options(addr, app, assets_dir, admin_token)
    }

    /// Binds and starts the server with an explicit optional admin token (`Some(secret)` enforces
    /// `X-Admin-Token` / `Authorization: Bearer` on admin write routes; `None` allows public
    /// interactive demo edits).
    pub fn bind_with_options(
        addr: &str,
        app: Arc<PgShopApp>,
        assets_dir: PathBuf,
        admin_token: Option<String>,
    ) -> io::Result<Self> {
        STARTED_UNIX_NS.get_or_init(now_unix_ns);
        let assets = Arc::new(assets_dir);
        let token = Arc::new(admin_token.filter(|s| !s.is_empty()));
        let config = HttpServerConfig::default();
        let inner = HttpServer::bind(addr, config, move |req: &HttpRequest| {
            handle_pg_request(req, &app, &assets, token.as_deref())
        })?;
        Ok(Self { inner })
    }

    /// Returns the bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }
}

fn handle_pg_request(
    req: &HttpRequest,
    app: &PgShopApp,
    assets_dir: &Path,
    admin_token: Option<&str>,
) -> HttpResponse {
    let path = req.path.as_str();
    let method = req.method.as_str();
    let query_str = req.target.split_once('?').map_or("", |(_, qs)| qs);
    let record_otel = path.starts_with("/api/") && !path.starts_with("/api/otel/");
    let t0 = Instant::now();
    let start_ms = now_unix_ms();
    let mut ctx = RequestTraceCtx {
        trace_id: app.next_hex_id(32),
        root_span_id: app.next_hex_id(16),
        sql_spans: Vec::new(),
        query_json: Vec::new(),
    };

    let (route_label, resp) = match (method, path) {
        ("GET", "/healthz") => (
            "/healthz",
            HttpResponse::json(200, "OK", json!({ "ok": true }).to_string()),
        ),
        ("GET", "/readyz") => (
            "/readyz",
            match app.ensure_ready() {
                Ok(()) => HttpResponse::json(200, "OK", json!({ "ready": true }).to_string()),
                Err(e) => HttpResponse::json(
                    503,
                    "Service Unavailable",
                    json!({ "ready": false, "error": e }).to_string(),
                ),
            },
        ),
        ("GET", "/monitoring" | "/otel") => (
            "/monitoring",
            HttpResponse::new(
                200,
                "OK",
                "text/html; charset=utf-8",
                OTEL_INDEX_HTML.as_bytes().to_vec(),
            ),
        ),
        ("GET", p) if p.starts_with("/monitoring/") => (
            "/monitoring",
            HttpResponse::new(
                200,
                "OK",
                "text/html; charset=utf-8",
                OTEL_INDEX_HTML.as_bytes().to_vec(),
            ),
        ),
        ("GET", "/otel.js") => (
            "/otel.js",
            serve_otel_asset(
                assets_dir,
                "app.js",
                "application/javascript; charset=utf-8",
            ),
        ),
        ("GET", "/otel.css") => (
            "/otel.css",
            serve_otel_asset(assets_dir, "styles.css", "text/css; charset=utf-8"),
        ),
        ("GET", "/" | "/index.html" | "/analytics" | "/sql" | "/orders" | "/admin") => (
            "/",
            HttpResponse::new(
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes().to_vec(),
            ),
        ),
        ("GET", p) if p.starts_with("/c/") || p.starts_with("/p/") || p.starts_with("/admin/") => (
            "/",
            HttpResponse::new(
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes().to_vec(),
            ),
        ),
        ("GET", "/app.js") => (
            "/app.js",
            serve_asset(
                assets_dir,
                "app.js",
                "application/javascript; charset=utf-8",
            ),
        ),
        ("GET", "/styles.css") => (
            "/styles.css",
            serve_asset(assets_dir, "styles.css", "text/css; charset=utf-8"),
        ),
        ("GET", "/api/health") => (
            "/api/health",
            match app.health(&mut ctx) {
                Ok(v) => HttpResponse::json(200, "OK", v.to_string()),
                Err(e) => HttpResponse::json(
                    503,
                    "Service Unavailable",
                    json!({ "ok": false, "mode": "pgwire", "error": e }).to_string(),
                ),
            },
        ),
        ("GET", "/api/memory") => (
            "/api/memory",
            HttpResponse::json(200, "OK", memory_json().to_string()),
        ),
        ("GET", "/api/categories") => ("/api/categories", json_res(app.categories(&mut ctx))),
        ("GET", "/api/suggest") => {
            let qs = parse_query_params(query_str);
            let q = qs.get("q").map(String::as_str).unwrap_or("");
            let cat = qs.get("category").and_then(|s| s.parse::<i64>().ok());
            ("/api/suggest", json_res(app.suggest(q, cat, &mut ctx)))
        }
        ("GET", "/api/products") => (
            "/api/products",
            json_res(app.list_products(query_str, &mut ctx)),
        ),
        // Match `/api/products/:id/reviews` BEFORE `/api/products/:id`!
        ("GET", p) if p.starts_with("/api/products/") && p.ends_with("/reviews") => {
            let resp = match parse_positive_id_between(p, "/api/products/", "/reviews") {
                Some(id) => json_res(app.list_reviews(id, query_str, &mut ctx)),
                None => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid product id" }).to_string(),
                ),
            };
            ("/api/products/:id/reviews", resp)
        }
        ("POST", p) if p.starts_with("/api/products/") && p.ends_with("/reviews") => {
            let resp = match (
                parse_positive_id_between(p, "/api/products/", "/reviews"),
                serde_json::from_slice::<serde_json::Value>(&req.body),
            ) {
                (Some(id), Ok(v)) => json_res(app.create_review(id, &v, &mut ctx)),
                (None, _) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid product id" }).to_string(),
                ),
                (_, Err(e)) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            };
            ("/api/products/:id/reviews", resp)
        }
        ("PATCH", p) if p.starts_with("/api/products/") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                let id_str = p
                    .trim_start_matches("/api/products/")
                    .split('/')
                    .next()
                    .unwrap_or("");
                match (
                    id_str.parse::<i64>(),
                    serde_json::from_slice::<serde_json::Value>(&req.body),
                ) {
                    (Ok(id), Ok(v)) => json_res(app.patch_product(id, &v, &mut ctx)),
                    (Err(_), _) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid product id" }).to_string(),
                    ),
                    (_, Err(e)) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/products/:id", resp)
        }
        ("GET", p) if p.starts_with("/api/products/") => {
            let id_str = p
                .trim_start_matches("/api/products/")
                .split('/')
                .next()
                .unwrap_or("");
            let manage = parse_query_params(query_str)
                .get("view")
                .map(String::as_str)
                == Some("manage");
            let resp = match id_str.parse::<i64>() {
                Ok(id) => json_res(app.get_product(id, manage, &mut ctx)),
                Err(_) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid product id" }).to_string(),
                ),
            };
            ("/api/products/:id", resp)
        }
        ("GET", "/api/cart") => {
            let qs = parse_query_params(query_str);
            let uid = qs
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            ("/api/cart", json_res(app.get_cart(uid, &mut ctx)))
        }
        ("POST", "/api/cart/items") => {
            let resp = match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) => {
                    let uid = v.get("user_id").and_then(|x| x.as_i64()).unwrap_or(1);
                    let pid = v.get("product_id").and_then(|x| x.as_i64()).unwrap_or(0);
                    let qty = v.get("qty").and_then(|x| x.as_i64()).unwrap_or(1);
                    json_res(app.upsert_cart_item(uid, pid, qty, &mut ctx))
                }
                Err(e) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            };
            ("/api/cart/items", resp)
        }
        ("DELETE", p) if p.starts_with("/api/cart/items/") => {
            let id_str = p
                .trim_start_matches("/api/cart/items/")
                .split('/')
                .next()
                .unwrap_or("");
            let qs = parse_query_params(query_str);
            let uid = qs
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            let resp = match id_str.parse::<i64>() {
                Ok(pid) => json_res(app.upsert_cart_item(uid, pid, 0, &mut ctx)),
                Err(_) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid product id" }).to_string(),
                ),
            };
            ("/api/cart/items/:id", resp)
        }
        ("POST", "/api/checkout") => {
            let resp = match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) => json_res(app.checkout(&v, &mut ctx)),
                Err(e) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            };
            ("/api/checkout", resp)
        }
        ("POST", p) if p.starts_with("/api/orders/") && p.ends_with("/transition") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                match (
                    parse_positive_id_between(p, "/api/orders/", "/transition"),
                    serde_json::from_slice::<serde_json::Value>(&req.body),
                ) {
                    (Some(id), Ok(v)) => status_json_res(app.transition_order(id, &v, &mut ctx)),
                    (None, _) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid order id" }).to_string(),
                    ),
                    (_, Err(e)) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/orders/:id/transition", resp)
        }
        ("POST", p) if p.starts_with("/api/orders/") && p.ends_with("/cancel") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                match parse_positive_id_between(p, "/api/orders/", "/cancel") {
                    Some(id) => status_json_res(app.cancel_order(id, &mut ctx)),
                    None => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid order id" }).to_string(),
                    ),
                }
            };
            ("/api/orders/:id/cancel", resp)
        }
        ("GET", p) if p.starts_with("/api/orders/") => {
            let id_str = p
                .trim_start_matches("/api/orders/")
                .split('/')
                .next()
                .unwrap_or("");
            let resp = match id_str.parse::<i64>() {
                Ok(id) => json_res(app.get_order(id, &mut ctx)),
                Err(_) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid order id" }).to_string(),
                ),
            };
            ("/api/orders/:id", resp)
        }
        ("GET", "/api/orders") => (
            "/api/orders",
            json_res(app.list_orders(query_str, &mut ctx)),
        ),
        ("PATCH", p) if p.starts_with("/api/customers/") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                let id_str = p
                    .trim_start_matches("/api/customers/")
                    .split('/')
                    .next()
                    .unwrap_or("");
                match (
                    id_str.parse::<i64>(),
                    serde_json::from_slice::<serde_json::Value>(&req.body),
                ) {
                    (Ok(id), Ok(v)) => json_res(app.patch_customer(id, &v, &mut ctx)),
                    (Err(_), _) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid customer id" }).to_string(),
                    ),
                    (_, Err(e)) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/customers/:id", resp)
        }
        ("GET", p) if p.starts_with("/api/customers/") => {
            let id_str = p
                .trim_start_matches("/api/customers/")
                .split('/')
                .next()
                .unwrap_or("");
            let resp = match id_str.parse::<i64>() {
                Ok(id) => json_res(app.get_customer(id, &mut ctx)),
                Err(_) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid customer id" }).to_string(),
                ),
            };
            ("/api/customers/:id", resp)
        }
        ("GET", "/api/customers") => (
            "/api/customers",
            json_res(app.list_customers(query_str, &mut ctx)),
        ),
        ("GET", "/api/inventory") => (
            "/api/inventory",
            json_res(app.admin_inventory(query_str, &mut ctx)),
        ),
        ("POST", "/api/inventory/adjust") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                match serde_json::from_slice::<serde_json::Value>(&req.body) {
                    Ok(v) => match app.admin_adjust_inventory(&v, &mut ctx) {
                        Ok(out) => HttpResponse::json(200, "OK", out.to_string()),
                        Err((st, msg)) => {
                            let reason = match st {
                                404 => "Not Found",
                                409 => "Conflict",
                                500 => "Internal Server Error",
                                _ => "Bad Request",
                            };
                            HttpResponse::json(st, reason, json!({ "error": msg }).to_string())
                        }
                    },
                    Err(e) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/inventory/adjust", resp)
        }
        ("GET", "/api/shipments") => (
            "/api/shipments",
            json_res(app.admin_list_shipments(query_str, &mut ctx)),
        ),
        ("POST", p) if p.starts_with("/api/shipments/") && p.ends_with("/status") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                match (
                    parse_positive_id_between(p, "/api/shipments/", "/status"),
                    serde_json::from_slice::<serde_json::Value>(&req.body),
                ) {
                    (Some(id), Ok(v)) => json_res(app.admin_update_shipment(id, &v, &mut ctx)),
                    (None, _) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid shipment id" }).to_string(),
                    ),
                    (_, Err(e)) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/shipments/:id/status", resp)
        }
        ("GET", "/api/reviews") => (
            "/api/reviews",
            json_res(app.admin_list_reviews(query_str, &mut ctx)),
        ),
        ("POST", p) if p.starts_with("/api/reviews/") && p.ends_with("/moderate") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                match (
                    parse_positive_id_between(p, "/api/reviews/", "/moderate"),
                    serde_json::from_slice::<serde_json::Value>(&req.body),
                ) {
                    (Some(id), Ok(v)) => json_res(app.moderate_review(id, &v, &mut ctx)),
                    (None, _) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": "invalid review id" }).to_string(),
                    ),
                    (_, Err(e)) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": e.to_string() }).to_string(),
                    ),
                }
            };
            ("/api/reviews/:id/moderate", resp)
        }
        ("GET", "/api/session/customer") => {
            let qs = parse_query_params(query_str);
            let uid = qs.get("user_id").and_then(|s| s.parse::<i64>().ok());
            (
                "/api/session/customer",
                json_res(app.session_customer(uid, &mut ctx)),
            )
        }
        ("POST", "/api/cart/event") => (
            "/api/cart/event",
            HttpResponse::json(200, "OK", json!({ "ok": true }).to_string()),
        ),
        ("POST", "/api/events/track") => {
            let resp = match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) => json_res(app.track_product_event(&v, &mut ctx)),
                Err(e) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            };
            ("/api/events/track", resp)
        }
        (
            "GET",
            "/api/analytics"
            | "/api/analytics/overview"
            | "/api/analytics/products"
            | "/api/admin/dashboard"
            | "/api/dashboard",
        ) => (
            "/api/dashboard",
            json_res(app.analytics(query_str, &mut ctx)),
        ),
        ("POST", "/v1/traces" | "/v1/logs" | "/v1/metrics") => {
            let resp = if req.body.len() > MAX_PUBLIC_OTLP_BYTES {
                HttpResponse::json(
                    413,
                    "Payload Too Large",
                    json!({
                        "error": format!("OTLP payload exceeds public demo limit ({MAX_PUBLIC_OTLP_BYTES} bytes)")
                    })
                    .to_string(),
                )
            } else {
                match serde_json::from_slice::<serde_json::Value>(&req.body) {
                    Ok(v) => {
                        let res = match path {
                            "/v1/traces" => app.otel.ingest_traces_json(&v),
                            "/v1/logs" => app.otel.ingest_logs_json(&v),
                            _ => app.otel.ingest_metrics_json(&v),
                        };
                        match res {
                            Ok(accepted) => HttpResponse::json(
                                200,
                                "OK",
                                json!({ "accepted": accepted }).to_string(),
                            ),
                            Err(e) => HttpResponse::json(
                                500,
                                "Internal Server Error",
                                json!({ "error": e }).to_string(),
                            ),
                        }
                    }
                    Err(e) => HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({ "error": format!("invalid OTLP JSON: {e}") }).to_string(),
                    ),
                }
            };
            (path, resp)
        }
        ("GET", "/api/otel/health") => (
            "/api/otel/health",
            HttpResponse::json(
                200,
                "OK",
                json!({
                    "status": "ok",
                    "storage": "rizzdb-column",
                    "retention_secs": app.otel.retention_secs(),
                })
                .to_string(),
            ),
        ),
        ("POST", "/api/otel/retention") => {
            let resp = if !admin_token_authorized(req, admin_token) {
                forbidden_admin_resp()
            } else {
                json_res(app.otel_retention(&req.body))
            };
            ("/api/otel/retention", resp)
        }
        ("GET", "/api/otel/overview" | "/api/otel/summary") => {
            ("/api/otel/overview", json_res(app.otel_overview(query_str)))
        }
        ("GET", "/api/otel/metrics") => {
            ("/api/otel/metrics", json_res(app.otel_metrics(query_str)))
        }
        ("GET", p) if p.starts_with("/api/otel/traces/") => {
            let tid = percent_decode(p.trim_start_matches("/api/otel/traces/"));
            (
                "/api/otel/traces/:id",
                json_res(app.otel_trace_detail(&tid)),
            )
        }
        ("GET", "/api/otel/traces" | "/api/otel/spans") => {
            ("/api/otel/traces", json_res(app.otel_traces(query_str)))
        }
        ("GET", "/api/otel/logs") => ("/api/otel/logs", json_res(app.otel_logs(query_str))),
        ("GET", "/api/session") => (
            "/api/session",
            json_res(app.session_customer(Some(1), &mut ctx)),
        ),
        ("POST", "/api/sql") => {
            let resp = match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) => {
                    let sql = v.get("sql").and_then(|s| s.as_str()).unwrap_or("");
                    json_res(app.run_readonly_sql(sql, &mut ctx))
                }
                Err(e) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            };
            ("/api/sql", resp)
        }
        _ => (
            path,
            HttpResponse::json(
                404,
                "Not Found",
                json!({ "error": format!("not found: {method} {path}") }).to_string(),
            ),
        ),
    };

    if record_otel {
        let duration_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        app.record_http_request(method, route_label, resp.status, start_ms, duration_ms, ctx);
    }
    resp
}

fn product_row_json(r: &PgRow) -> serde_json::Value {
    let cid = r.get_i64("category_id").unwrap_or(1);
    let color = r.get_str("color").unwrap_or("Obsidian Black");
    let stock = r.get_i64("stock").unwrap_or(0);
    let cat_schema = category_by_id(cid);
    let cat_name = cat_schema.map_or("Catalog", |c| c.name);
    let cat_slug = cat_schema.map_or("catalog", |c| c.slug);
    json!({
        "id": r.get_i64("id").unwrap_or(0),
        "sku": r.get_str("sku").unwrap_or(""),
        "name": r.get_str("name").unwrap_or(""),
        "brand": r.get_str("brand").unwrap_or(""),
        "category_id": cid,
        "category": cat_name,
        "category_name": cat_name,
        "category_slug": cat_slug,
        "price_cents": r.get_i64("price_cents").unwrap_or(0),
        "stock": stock,
        "in_stock": stock > 0,
        "rating_tenths": r.get_i64("rating_tenths").unwrap_or(45),
        "color": color,
        "color_hex": color_hex(color),
        "warranty_months": r.get_i64("warranty_months").unwrap_or(24),
    })
}

fn decode_specs_json(category_id: i64, raw_json: &str) -> Vec<serde_json::Value> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw_json)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(schema) = category_by_id(category_id) {
        for tf in schema.text_facets {
            if let Some(v) = map.get(tf.path).and_then(|x| x.as_str()) {
                out.push(json!({ "label": tf.label, "value": v }));
            }
        }
        for nf in schema.num_facets {
            if let Some(v) = map.get(nf.path).and_then(|x| x.as_i64()) {
                let formatted = if nf.unit.is_empty() {
                    v.to_string()
                } else {
                    format!("{v} {}", nf.unit)
                };
                out.push(json!({ "label": nf.label, "value": formatted }));
            }
        }
        for bf in schema.bool_facets {
            if let Some(v) = map.get(bf.path).and_then(|x| x.as_bool()) {
                out.push(json!({ "label": bf.label, "value": if v { "Yes" } else { "No" } }));
            }
        }
    }
    out
}

fn serve_asset(assets_dir: &Path, name: &str, content_type: &'static str) -> HttpResponse {
    let path = resolve_shop_asset_path(assets_dir, name);
    match std::fs::read(&path) {
        Ok(bytes) => HttpResponse::new(200, "OK", content_type, bytes),
        Err(_) => HttpResponse::new(
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            format!("asset not found: {name}").into_bytes(),
        ),
    }
}

fn serve_otel_asset(assets_dir: &Path, name: &str, content_type: &'static str) -> HttpResponse {
    let mut candidates = vec![assets_dir.join("otel").join(name)];
    if let Some(parent) = assets_dir.parent() {
        candidates.push(parent.join("otel").join(name));
    }
    if assets_dir.file_name().is_some_and(|n| n == "otel") {
        candidates.push(assets_dir.join(name));
    }
    for path in &candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return HttpResponse::new(200, "OK", content_type, bytes);
        }
    }
    HttpResponse::new(
        404,
        "Not Found",
        "text/plain; charset=utf-8",
        format!("otel asset not found: {name}").into_bytes(),
    )
}

fn json_res(res: Result<serde_json::Value, String>) -> HttpResponse {
    match res {
        Ok(v) => HttpResponse::json(200, "OK", v.to_string()),
        Err(e) => {
            let status = if e.contains("not found") { 404 } else { 400 };
            let reason = if status == 404 {
                "Not Found"
            } else {
                "Bad Request"
            };
            HttpResponse::json(status, reason, json!({ "error": e }).to_string())
        }
    }
}

fn status_json_res(res: Result<serde_json::Value, (u16, String)>) -> HttpResponse {
    match res {
        Ok(out) => HttpResponse::json(200, "OK", out.to_string()),
        Err((st, msg)) => {
            let reason = match st {
                404 => "Not Found",
                409 => "Conflict",
                500 => "Internal Server Error",
                _ => "Bad Request",
            };
            HttpResponse::json(st, reason, json!({ "error": msg }).to_string())
        }
    }
}

fn classify_tx_err(err: String) -> (u16, String) {
    if err.contains("40001") || err.contains("40P01") {
        (409, err)
    } else {
        (500, err)
    }
}

fn is_cancellable_order_status(status: &str) -> bool {
    matches!(status, "pending" | "paid" | "processing" | "packed")
}

fn is_valid_order_transition(from: &str, to: &str) -> bool {
    match from {
        "pending" => matches!(to, "paid" | "processing" | "packed"),
        "paid" => matches!(to, "processing" | "packed" | "shipped"),
        "processing" => matches!(to, "packed" | "shipped"),
        "packed" => to == "shipped",
        "shipped" => matches!(to, "delivered" | "returned"),
        "delivered" => to == "returned",
        _ => false,
    }
}

fn parse_positive_id_between(path: &str, prefix: &str, suffix: &str) -> Option<i64> {
    let raw = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok().filter(|&id| id > 0)
}

fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn split_csv(val: Option<&String>) -> Vec<String> {
    val.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn parse_pagination(
    params: &HashMap<String, String>,
    default_limit: usize,
    max_limit: usize,
    accept_before: bool,
) -> Result<(usize, usize, usize), String> {
    let limit = match params.get("limit") {
        None => default_limit,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                default_limit
            } else {
                let n = trimmed
                    .parse::<usize>()
                    .map_err(|_| format!("invalid limit parameter: {trimmed:?}"))?;
                if n == 0 {
                    return Err("limit must be at least 1".to_owned());
                }
                n.min(max_limit)
            }
        }
    };
    let page_raw = params
        .get("after")
        .or_else(|| {
            if accept_before {
                params.get("before")
            } else {
                None
            }
        })
        .or_else(|| params.get("page"));
    let page = match page_raw {
        None => 1,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                1
            } else {
                let p = trimmed
                    .parse::<usize>()
                    .map_err(|_| format!("invalid page parameter: {trimmed:?}"))?;
                if !(1..=MAX_DEMO_PAGE).contains(&p) {
                    return Err(format!("page must be between 1 and {MAX_DEMO_PAGE}"));
                }
                p
            }
        }
    };
    let offset = (page - 1)
        .checked_mul(limit)
        .ok_or_else(|| "pagination offset overflow".to_owned())?;
    Ok((limit, page, offset))
}

fn parse_query_params(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}
