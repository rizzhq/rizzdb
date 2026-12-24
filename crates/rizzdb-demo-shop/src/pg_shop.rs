//! Stateless decoupled `demo-shop` web backend communicating strictly with an external
//! `rizzdb-server` over the PostgreSQL wire protocol (`pgwire`) and scraping `/metrics` for OTel.
#![allow(clippy::disallowed_methods)] // HTTP server + wall-clock SQL latency tracing

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rizzdb_http::{HttpRequest, HttpResponse, HttpServer, HttpServerConfig};
use serde_json::json;

use crate::facets::{CATEGORY_SCHEMAS, COLORS, WARRANTIES, category_by_id, color_hex};
use crate::http::resolve_shop_asset_path;
use crate::pg_pool::{PgConfig, PgPool, PgResult};
use crate::seed::BRANDS;

const INDEX_HTML: &str = include_str!("../assets/index.html");

/// Recorded SQL span for the UI SQL inspector and `/api/otel/*` views.
#[derive(Clone, Debug)]
struct RecordedSpan {
    sql: String,
    ms: f64,
    rows: usize,
    start_unix_ns: u64,
    route: String,
    ok: bool,
}

/// Stateless web application state backed exclusively by a [`PgPool`] to `rizzdb-server`.
pub struct PgShopApp {
    pool: Arc<PgPool>,
    metrics_url: Option<String>,
    spans: Mutex<VecDeque<RecordedSpan>>,
    next_order_id: AtomicI64,
    next_item_id: AtomicI64,
    next_cart_id: AtomicI64,
}

impl PgShopApp {
    /// Connects to `rizzdb-server` via `cfg` and initializes sequence watermarks over `pgwire`.
    pub fn connect(cfg: PgConfig, metrics_url: Option<String>) -> Result<Self, String> {
        let pool = Arc::new(PgPool::connect(cfg)?);
        let max_id = |tbl: &str| -> i64 {
            pool.query(&format!("SELECT MAX(id) AS m FROM {tbl}"))
                .ok()
                .and_then(|r| r.rows.first().and_then(|row| row.get_i64("m")))
                .unwrap_or(0)
        };
        Ok(Self {
            next_order_id: AtomicI64::new(max_id("orders") + 1),
            next_item_id: AtomicI64::new(max_id("order_items") + 1),
            next_cart_id: AtomicI64::new(max_id("cart_items") + 1),
            pool,
            metrics_url,
            spans: Mutex::new(VecDeque::with_capacity(512)),
        })
    }

    fn record_span(&self, route: &str, sql: &str, ms: f64, rows: usize, start_ns: u64, ok: bool) {
        let mut guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 512 {
            guard.pop_front();
        }
        guard.push_back(RecordedSpan {
            sql: sql.to_owned(),
            ms,
            rows,
            start_unix_ns: start_ns,
            route: route.to_owned(),
            ok,
        });
    }

    fn timed_query(
        &self,
        route: &str,
        sql: &str,
        traces: &mut Vec<serde_json::Value>,
    ) -> Result<PgResult, String> {
        let start_ns = now_unix_ns();
        let t0 = Instant::now();
        let res = self.pool.query(sql);
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let (rows, ok) = match &res {
            Ok(r) => (r.rows.len(), true),
            Err(_) => (0, false),
        };
        self.record_span(route, sql, ms, rows, start_ns, ok);
        traces.push(json!({
            "sql": sql,
            "ms": (ms * 1000.0).round() / 1000.0,
            "rows": rows,
            "start_unix_ns": start_ns.to_string(),
        }));
        res
    }

    fn health(&self) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let count = |sql: &str, traces: &mut Vec<serde_json::Value>| -> i64 {
            self.timed_query("/api/health", sql, traces)
                .ok()
                .and_then(|r| r.rows.first().and_then(|row| row.get_i64("c")))
                .unwrap_or(0)
        };
        let products = count("SELECT COUNT(*) AS c FROM products", &mut traces);
        let orders = count("SELECT COUNT(*) AS c FROM orders", &mut traces);
        let users = count("SELECT COUNT(*) AS c FROM users", &mut traces);
        Ok(json!({
            "ok": true,
            "mode": "pgwire",
            "stats": {
                "products": products,
                "orders": orders,
                "users": users,
            },
            "queries": traces,
        }))
    }

    fn categories(&self) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let res = self.timed_query(
            "/api/categories",
            "SELECT category_id, COUNT(*) AS cnt FROM products GROUP BY category_id ORDER BY category_id ASC",
            &mut traces,
        )?;
        let mut counts = std::collections::HashMap::new();
        let mut total_products: i64 = 0;
        for row in &res.rows {
            if let (Some(cid), Some(cnt)) = (row.get_i64("category_id"), row.get_i64("cnt")) {
                counts.insert(cid, cnt);
                total_products += cnt;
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
            "queries": traces,
        }))
    }

    fn suggest(&self, q: &str, cat: Option<i64>) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let trimmed = q.trim();
        if trimmed.is_empty() {
            return Ok(json!({ "suggestions": [], "queries": traces }));
        }
        let esc = sql_escape(trimmed);
        let cat_clause = cat.map_or_else(String::new, |c| format!(" AND category_id = {c}"));
        let sql = format!(
            "SELECT id, name, brand, price_cents, category_id FROM products \
             WHERE fts_match('{esc}'){cat_clause} \
             ORDER BY rating_tenths DESC, id ASC LIMIT 6"
        );
        let res = self.timed_query("/api/suggest", &sql, &mut traces)?;
        let items: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "name": r.get_str("name").unwrap_or(""),
                    "brand": r.get_str("brand").unwrap_or(""),
                    "price_cents": r.get_i64("price_cents").unwrap_or(0),
                    "category_id": r.get_i64("category_id").unwrap_or(1),
                })
            })
            .collect();
        Ok(json!({ "suggestions": items, "queries": traces }))
    }

    fn list_products(&self, query_str: &str) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let params = parse_query_params(query_str);
        let q = params.get("q").map(String::as_str).unwrap_or("").trim();
        let cat = params.get("category").and_then(|s| s.parse::<i64>().ok());
        let brand = params.get("brand").map(String::as_str).unwrap_or("").trim();
        let in_stock = params
            .get("in_stock")
            .is_some_and(|s| s == "true" || s == "1");
        let sort = params.get("sort").map(String::as_str).unwrap_or("featured");
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(24)
            .clamp(1, 100);
        let page = params
            .get("page")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let offset = (page - 1) * limit;

        let mut conds = Vec::new();
        if !q.is_empty() {
            conds.push(format!("fts_match('{}')", sql_escape(q)));
        }
        if let Some(c) = cat {
            conds.push(format!("category_id = {c}"));
        }
        if !brand.is_empty() {
            let parts: Vec<String> = brand
                .split(',')
                .filter(|b| !b.trim().is_empty())
                .map(|b| format!("'{}'", sql_escape(b.trim())))
                .collect();
            if !parts.is_empty() {
                conds.push(format!("brand IN ({})", parts.join(", ")));
            }
        }
        if in_stock {
            conds.push("stock > 0".to_owned());
        }
        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };

        let order_sql = match sort {
            "price_asc" => "ORDER BY price_cents ASC, id ASC".to_owned(),
            "price_desc" => "ORDER BY price_cents DESC, id ASC".to_owned(),
            "rating" => "ORDER BY rating_tenths DESC, id ASC".to_owned(),
            _ => "ORDER BY rating_tenths DESC, id ASC".to_owned(),
        };

        let list_sql = format!(
            "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
             FROM products{where_sql} {order_sql} LIMIT {limit} OFFSET {offset}"
        );
        let rows_res = self.timed_query("/api/products", &list_sql, &mut traces)?;

        let count_sql = format!("SELECT COUNT(*) AS c FROM products{where_sql}");
        let total = self
            .timed_query("/api/products", &count_sql, &mut traces)?
            .rows
            .first()
            .and_then(|r| r.get_i64("c"))
            .unwrap_or(0);

        // Disjunctive brand facet counts (exclude brand filter so multi-select stays alive).
        let brand_conds: Vec<String> = conds
            .iter()
            .filter(|c| !c.starts_with("brand IN "))
            .cloned()
            .collect();
        let brand_where = if brand_conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", brand_conds.join(" AND "))
        };
        let facet_sql = format!(
            "SELECT brand, COUNT(*) AS cnt FROM products{brand_where} GROUP BY brand ORDER BY cnt DESC LIMIT 12"
        );
        let brand_facets: Vec<serde_json::Value> = self
            .timed_query("/api/products", &facet_sql, &mut traces)
            .map(|r| {
                r.rows
                    .iter()
                    .map(|row| {
                        json!({
                            "value": row.get_str("brand").unwrap_or(""),
                            "count": row.get_i64("cnt").unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let products: Vec<serde_json::Value> = rows_res
            .rows
            .iter()
            .map(|r| {
                let cid = r.get_i64("category_id").unwrap_or(1);
                let color = r.get_str("color").unwrap_or("Obsidian");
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
            })
            .collect();

        let has_more = (offset + products.len()) < usize::try_from(total).unwrap_or(0);
        let next_cursor = has_more.then(|| (page + 1).to_string());

        Ok(json!({
            "items": products,
            "products": products,
            "total": total,
            "page": page,
            "limit": limit,
            "has_more": has_more,
            "next_cursor": next_cursor,
            "facets": {
                "brands": brand_facets,
                "brand": brand_facets,
            },
            "queries": traces,
        }))
    }

    fn session_customer(&self, requested_id: Option<i64>) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let uid = requested_id.filter(|&id| id > 0).unwrap_or(1);
        let sql = format!("SELECT id, name, email, city FROM users WHERE id = {uid} LIMIT 1");
        let res = self.timed_query("/api/session/customer", &sql, &mut traces)?;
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
        Ok(json!({ "customer": customer, "queries": traces }))
    }

    fn list_orders(&self, query_str: &str) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let params = parse_query_params(query_str);
        let uid = params.get("user_id").and_then(|s| s.parse::<i64>().ok());
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(20)
            .clamp(1, 100);
        let where_sql = uid.map_or_else(String::new, |id| format!(" WHERE user_id = {id}"));
        let sql = format!(
            "SELECT id, user_id, status, total_cents, created_at FROM orders{where_sql} ORDER BY id DESC LIMIT {limit}"
        );
        let res = self.timed_query("/api/orders", &sql, &mut traces)?;
        let items: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "user_id": r.get_i64("user_id").unwrap_or(1),
                    "status": r.get_str("status").unwrap_or("paid"),
                    "total_cents": r.get_i64("total_cents").unwrap_or(0),
                    "created_at": r.get_str("created_at").unwrap_or(""),
                })
            })
            .collect();
        Ok(json!({
            "items": items,
            "orders": items,
            "has_more": false,
            "next_cursor": serde_json::Value::Null,
            "queries": traces,
        }))
    }

    fn get_product(&self, id: i64) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let sql = format!(
            "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months \
             FROM products WHERE id = {id}"
        );
        let res = self.timed_query("/api/products/:id", &sql, &mut traces)?;
        let Some(r) = res.rows.first() else {
            return Err("product not found".to_owned());
        };
        let cid = r.get_i64("category_id").unwrap_or(1);
        let color = r.get_str("color").unwrap_or("Obsidian");
        let stock = r.get_i64("stock").unwrap_or(0);
        let cat_schema = category_by_id(cid);
        let cat_name = cat_schema.map_or("Catalog", |c| c.name);
        let cat_slug = cat_schema.map_or("catalog", |c| c.slug);
        Ok(json!({
            "product": {
                "id": r.get_i64("id").unwrap_or(id),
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
            },
            "queries": traces,
        }))
    }

    fn checkout(&self, body: &serde_json::Value) -> Result<serde_json::Value, String> {
        let user_id = body.get("user_id").and_then(|v| v.as_i64()).unwrap_or(1);
        let items = body
            .get("items")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "missing items array".to_owned())?;
        if items.is_empty() {
            return Err("checkout requires at least one item".to_owned());
        }

        let mut traces = Vec::new();
        let mut conn = self.pool.get()?;
        let t0 = Instant::now();
        let start_ns = now_unix_ns();
        conn.query("BEGIN")?;

        let mut total_cents = 0i64;
        let mut resolved: Vec<(i64, i64, i64, i64)> = Vec::new();
        for item in items {
            let pid = item
                .get("product_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "invalid product_id".to_owned())?;
            let qty = item.get("qty").and_then(|v| v.as_i64()).unwrap_or(1).max(1);
            let sel = conn.query(&format!(
                "SELECT stock, price_cents, category_id FROM products WHERE id = {pid} FOR UPDATE"
            ));
            let res = match sel {
                Ok(r) => r,
                Err(e) => {
                    let _ = conn.query("ROLLBACK");
                    return Err(e);
                }
            };
            let Some(row) = res.rows.first() else {
                let _ = conn.query("ROLLBACK");
                return Err(format!("product {pid} not found"));
            };
            let stock = row.get_i64("stock").unwrap_or(0);
            let price = row.get_i64("price_cents").unwrap_or(0);
            let cid = row.get_i64("category_id").unwrap_or(1);
            if stock < qty {
                let _ = conn.query("ROLLBACK");
                return Err(format!("insufficient stock for product {pid}"));
            }
            if let Err(e) = conn.query(&format!(
                "UPDATE products SET stock = stock - {qty}, in_stock = (stock - {qty} > 0) WHERE id = {pid}"
            )) {
                let _ = conn.query("ROLLBACK");
                return Err(e);
            }
            total_cents += price * qty;
            resolved.push((pid, cid, qty, price));
        }

        let order_id = self.next_order_id.fetch_add(1, Ordering::Relaxed);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        if let Err(e) = conn.query(&format!(
            "INSERT INTO orders (id, user_id, status, total_cents, week, created_at_ms) \
             VALUES ({order_id}, {user_id}, 'paid', {total_cents}, 11, {now_ms})"
        )) {
            let _ = conn.query("ROLLBACK");
            return Err(e);
        }
        for (pid, cid, qty, price) in &resolved {
            let item_id = self.next_item_id.fetch_add(1, Ordering::Relaxed);
            let line_total = price * qty;
            if let Err(e) = conn.query(&format!(
                "INSERT INTO order_items (id, order_id, product_id, category_id, qty, unit_price_cents, line_total_cents) \
                 VALUES ({item_id}, {order_id}, {pid}, {cid}, {qty}, {price}, {line_total})"
            )) {
                let _ = conn.query("ROLLBACK");
                return Err(e);
            }
        }
        conn.query("COMMIT")?;

        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let sql_desc =
            "BEGIN; SELECT ... FOR UPDATE; UPDATE products; INSERT orders/order_items; COMMIT";
        self.record_span(
            "/api/checkout",
            sql_desc,
            ms,
            resolved.len(),
            start_ns,
            true,
        );
        traces.push(json!({
            "sql": sql_desc,
            "ms": (ms * 1000.0).round() / 1000.0,
            "rows": resolved.len(),
            "start_unix_ns": start_ns.to_string(),
        }));

        Ok(json!({
            "order_id": order_id,
            "status": "paid",
            "total_cents": total_cents,
            "items": resolved.len(),
            "queries": traces,
        }))
    }

    fn analytics(&self) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let status_res = self.timed_query(
            "/api/analytics",
            "SELECT status, COUNT(*) AS orders, SUM(total_cents) AS revenue_cents FROM orders GROUP BY status ORDER BY revenue_cents DESC",
            &mut traces,
        )?;
        let by_status: Vec<serde_json::Value> = status_res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "status": r.get_str("status").unwrap_or(""),
                    "orders": r.get_i64("orders").unwrap_or(0),
                    "revenue_cents": r.get_i64("revenue_cents").unwrap_or(0),
                })
            })
            .collect();

        let top_res = self.timed_query(
            "/api/analytics",
            "SELECT p.id, p.name, p.brand, SUM(oi.qty) AS units, SUM(oi.qty * oi.unit_price_cents) AS revenue_cents \
             FROM order_items oi JOIN products p ON p.id = oi.product_id \
             GROUP BY p.id, p.name, p.brand ORDER BY revenue_cents DESC LIMIT 10",
            &mut traces,
        )?;
        let top_products: Vec<serde_json::Value> = top_res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "name": r.get_str("name").unwrap_or(""),
                    "brand": r.get_str("brand").unwrap_or(""),
                    "units": r.get_i64("units").unwrap_or(0),
                    "revenue_cents": r.get_i64("revenue_cents").unwrap_or(0),
                })
            })
            .collect();

        Ok(json!({
            "by_status": by_status,
            "top_products": top_products,
            "queries": traces,
        }))
    }

    fn run_readonly_sql(&self, sql: &str) -> Result<serde_json::Value, String> {
        let trimmed = sql.trim();
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("SELECT ")
            && !upper.starts_with("WITH ")
            && !upper.starts_with("EXPLAIN ")
            && !upper.starts_with("SHOW ")
        {
            return Err("read-only SQL explorer accepts SELECT/WITH/EXPLAIN/SHOW only".to_owned());
        }
        let mut traces = Vec::new();
        let res = self.timed_query("/api/sql", trimmed, &mut traces)?;
        let rows: Vec<Vec<serde_json::Value>> = res
            .rows
            .iter()
            .map(|r| {
                (0..r.columns().len())
                    .map(|i| match r.col(i) {
                        Some(v) => serde_json::Value::String(v.to_owned()),
                        None => serde_json::Value::Null,
                    })
                    .collect()
            })
            .collect();
        Ok(json!({
            "columns": *res.columns,
            "rows": rows,
            "row_count": rows.len(),
            "queries": traces,
        }))
    }

    fn otel_summary(&self) -> serde_json::Value {
        let spans = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        let total_spans = spans.len();
        let error_spans = spans.iter().filter(|s| !s.ok).count();
        let avg_ms = if total_spans == 0 {
            0.0
        } else {
            spans.iter().map(|s| s.ms).sum::<f64>() / total_spans as f64
        };
        let recent: Vec<serde_json::Value> = spans
            .iter()
            .rev()
            .take(50)
            .map(|s| {
                json!({
                    "route": s.route,
                    "sql": s.sql,
                    "ms": (s.ms * 1000.0).round() / 1000.0,
                    "rows": s.rows,
                    "ok": s.ok,
                    "start_unix_ns": s.start_unix_ns.to_string(),
                })
            })
            .collect();
        drop(spans);

        let server_metrics = self
            .metrics_url
            .as_deref()
            .and_then(|url| ureq::get(url).call().ok())
            .and_then(|mut resp| resp.body_mut().read_to_string().ok());

        json!({
            "mode": "pgwire",
            "spans_recorded": total_spans,
            "error_spans": error_spans,
            "avg_sql_ms": (avg_ms * 1000.0).round() / 1000.0,
            "recent_spans": recent,
            "server_metrics_reachable": server_metrics.is_some(),
            "server_metrics_bytes": server_metrics.as_ref().map_or(0, String::len),
        })
    }

    fn get_cart(&self, user_id: i64) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let sql = format!(
            "SELECT c.id, c.product_id, c.qty, p.name, p.price_cents, p.stock \
             FROM cart_items c JOIN products p ON p.id = c.product_id \
             WHERE c.user_id = {user_id} ORDER BY c.id ASC"
        );
        let res = self.timed_query("/api/cart", &sql, &mut traces)?;
        let items: Vec<serde_json::Value> = res
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "product_id": r.get_i64("product_id").unwrap_or(0),
                    "qty": r.get_i64("qty").unwrap_or(1),
                    "name": r.get_str("name").unwrap_or(""),
                    "price_cents": r.get_i64("price_cents").unwrap_or(0),
                    "stock": r.get_i64("stock").unwrap_or(0),
                })
            })
            .collect();
        Ok(json!({ "items": items, "queries": traces }))
    }

    fn upsert_cart_item(
        &self,
        user_id: i64,
        product_id: i64,
        qty: i64,
    ) -> Result<serde_json::Value, String> {
        let mut traces = Vec::new();
        let _ = self.timed_query(
            "/api/cart",
            &format!(
                "DELETE FROM cart_items WHERE user_id = {user_id} AND product_id = {product_id}"
            ),
            &mut traces,
        )?;
        if qty > 0 {
            let cid = self.next_cart_id.fetch_add(1, Ordering::Relaxed);
            let now_s = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let _ = self.timed_query(
                "/api/cart",
                &format!(
                    "INSERT INTO cart_items (id, user_id, product_id, qty, updated_at) \
                     VALUES ({cid}, {user_id}, {product_id}, {qty}, {now_s})"
                ),
                &mut traces,
            )?;
        }
        self.get_cart(user_id)
    }
}

/// Running stateless `demo-shop` HTTP server connected to `rizzdb-server` over `pgwire`.
pub struct PgDemoHttpServer {
    inner: HttpServer,
}

impl PgDemoHttpServer {
    /// Binds and starts the stateless `demo-shop` HTTP server on `addr`.
    pub fn bind_with_assets(
        addr: &str,
        app: Arc<PgShopApp>,
        assets_dir: PathBuf,
    ) -> io::Result<Self> {
        let assets = Arc::new(assets_dir);
        let config = HttpServerConfig::default();
        let inner = HttpServer::bind(addr, config, move |req: &HttpRequest| {
            handle_pg_request(req, &app, &assets)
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
    assets_dir: &std::path::Path,
) -> HttpResponse {
    let path = req.path.as_str();
    let method = req.method.as_str();
    let query_str = req.target.split_once('?').map_or("", |(_, qs)| qs);
    match (method, path) {
        ("GET", "/healthz") => HttpResponse::json(200, "OK", json!({ "ok": true }).to_string()),
        ("GET", "/readyz") => match app.pool.query("SELECT 1") {
            Ok(_) => HttpResponse::json(200, "OK", json!({ "ready": true }).to_string()),
            Err(e) => HttpResponse::json(
                503,
                "Service Unavailable",
                json!({ "ready": false, "error": e }).to_string(),
            ),
        },
        (
            "GET",
            "/" | "/index.html" | "/analytics" | "/sql" | "/orders" | "/admin" | "/otel"
            | "/monitoring",
        ) => HttpResponse::new(
            200,
            "OK",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes().to_vec(),
        ),
        ("GET", p) if p.starts_with("/c/") || p.starts_with("/p/") || p.starts_with("/admin/") => {
            HttpResponse::new(
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes().to_vec(),
            )
        }
        ("GET", "/app.js") => serve_asset(
            assets_dir,
            "app.js",
            "application/javascript; charset=utf-8",
        ),
        ("GET", "/styles.css") => serve_asset(assets_dir, "styles.css", "text/css; charset=utf-8"),
        ("GET", "/api/health") => json_res(app.health()),
        ("GET", "/api/memory") => {
            HttpResponse::json(200, "OK", json!({ "mode": "pgwire" }).to_string())
        }
        ("GET", "/api/categories") => json_res(app.categories()),
        ("GET", "/api/suggest") => {
            let qs = parse_query_params(query_str);
            let q = qs.get("q").map(String::as_str).unwrap_or("");
            let cat = qs.get("category").and_then(|s| s.parse::<i64>().ok());
            json_res(app.suggest(q, cat))
        }
        ("GET", "/api/products") => json_res(app.list_products(query_str)),
        ("GET", p) if p.starts_with("/api/products/") => {
            let id_str = p
                .trim_start_matches("/api/products/")
                .split('/')
                .next()
                .unwrap_or("");
            match id_str.parse::<i64>() {
                Ok(id) => json_res(app.get_product(id)),
                Err(_) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": "invalid product id" }).to_string(),
                ),
            }
        }
        ("GET", "/api/cart") => {
            let qs = parse_query_params(query_str);
            let uid = qs
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            json_res(app.get_cart(uid))
        }
        ("POST", "/api/cart/items") => {
            match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) => {
                    let uid = v.get("user_id").and_then(|x| x.as_i64()).unwrap_or(1);
                    let pid = v.get("product_id").and_then(|x| x.as_i64()).unwrap_or(0);
                    let qty = v.get("qty").and_then(|x| x.as_i64()).unwrap_or(1);
                    json_res(app.upsert_cart_item(uid, pid, qty))
                }
                Err(e) => HttpResponse::json(
                    400,
                    "Bad Request",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("POST", "/api/checkout") => match serde_json::from_slice::<serde_json::Value>(&req.body) {
            Ok(v) => json_res(app.checkout(&v)),
            Err(e) => HttpResponse::json(
                400,
                "Bad Request",
                json!({ "error": e.to_string() }).to_string(),
            ),
        },
        ("GET", "/api/orders") => json_res(app.list_orders(query_str)),
        ("GET", "/api/session/customer") => {
            let qs = parse_query_params(query_str);
            let uid = qs.get("user_id").and_then(|s| s.parse::<i64>().ok());
            json_res(app.session_customer(uid))
        }
        ("POST", "/api/events/track" | "/api/cart/event") => {
            HttpResponse::json(200, "OK", json!({ "ok": true }).to_string())
        }
        (
            "GET",
            "/api/analytics"
            | "/api/analytics/overview"
            | "/api/analytics/products"
            | "/api/admin/dashboard"
            | "/api/dashboard",
        ) => json_res(app.analytics()),
        (
            "GET",
            "/api/otel/summary" | "/api/otel/spans" | "/api/otel/metrics" | "/api/otel/overview"
            | "/api/otel/traces" | "/api/otel/logs",
        ) => HttpResponse::json(200, "OK", app.otel_summary().to_string()),
        ("GET", "/api/session") => json_res(app.session_customer(Some(1))),
        ("POST", "/api/sql") => match serde_json::from_slice::<serde_json::Value>(&req.body) {
            Ok(v) => {
                let sql = v.get("sql").and_then(|s| s.as_str()).unwrap_or("");
                json_res(app.run_readonly_sql(sql))
            }
            Err(e) => HttpResponse::json(
                400,
                "Bad Request",
                json!({ "error": e.to_string() }).to_string(),
            ),
        },
        _ => HttpResponse::json(
            404,
            "Not Found",
            json!({ "error": format!("not found: {method} {path}") }).to_string(),
        ),
    }
}

fn serve_asset(
    assets_dir: &std::path::Path,
    name: &str,
    content_type: &'static str,
) -> HttpResponse {
    let path = resolve_shop_asset_path(assets_dir, name);
    match std::fs::read(&path) {
        Ok(bytes) => HttpResponse::new(200, "OK", content_type, bytes),
        Err(_) => HttpResponse::new(
            200,
            "OK",
            "text/html; charset=utf-8",
            b"<!doctype html><html><body><h1>RizzDB Demo Shop (pgwire)</h1></body></html>".to_vec(),
        ),
    }
}

fn json_res(res: Result<serde_json::Value, String>) -> HttpResponse {
    match res {
        Ok(v) => HttpResponse::json(200, "OK", v.to_string()),
        Err(e) => HttpResponse::json(400, "Bad Request", json!({ "error": e }).to_string()),
    }
}

fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn parse_query_params(qs: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_owned(), v.replace('+', " "));
        }
    }
    map
}
