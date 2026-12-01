//! Business logic, SQL queries, transactional checkout, and cohort analytics for the demo e-shop.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for the UI SQL inspector

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use rizzdb::events::{CohortQuery, EventExpr, EventStore};
use rizzdb::{Database, Result, Value};
use serde_json::json;

use crate::seed::CATEGORIES;

/// A single timed database operation recorded for the UI's SQL/Latency Inspector.
#[derive(Clone, Debug)]
pub struct QueryTrace {
    /// SQL statement or EventStore operation description.
    pub sql: String,
    /// Execution duration in milliseconds.
    pub ms: f64,
    /// Rows or items returned.
    pub rows: usize,
}

impl QueryTrace {
    fn to_json(&self) -> serde_json::Value {
        json!({
            "sql": self.sql,
            "ms": (self.ms * 1000.0).round() / 1000.0,
            "rows": self.rows,
        })
    }
}

/// Filter & pagination parameters for `GET /api/products`.
#[derive(Clone, Debug, Default)]
pub struct ProductFilter {
    /// Optional category ID (`1..=8`).
    pub category_id: Option<i64>,
    /// Optional brand exact match.
    pub brand: Option<String>,
    /// Optional in-stock filter.
    pub in_stock: Option<bool>,
    /// Optional minimum price in cents.
    pub min_price_cents: Option<i64>,
    /// Optional maximum price in cents.
    pub max_price_cents: Option<i64>,
    /// Optional case-sensitive substring search (`LIKE`).
    pub q: Option<String>,
    /// Sort mode: `"price_asc"`, `"price_desc"`, `"rating_desc"`, `"id_asc"`.
    pub sort: String,
    /// 1-based page number.
    pub page: usize,
    /// Page size (`1..=100`).
    pub limit: usize,
}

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
        Ok(json!({
            "ok": true,
            "stats": {
                "products": products,
                "orders": orders,
                "users": users,
                "event_marks": event_marks,
                "cached_event_buckets": self.events.cached_buckets(),
            },
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Faceted catalog search, sorting, and pagination.
    pub fn list_products(&self, f: &ProductFilter) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let limit = f.limit.clamp(1, 100);
        let page = f.page.max(1);
        let offset = (page - 1) * limit;

        let where_clause = build_product_where(f);
        let order_by = match f.sort.as_str() {
            "price_asc" => "price_cents ASC, id ASC",
            "price_desc" => "price_cents DESC, id ASC",
            "rating_desc" => "rating_tenths DESC, id ASC",
            _ => "id ASC",
        };

        // 1. Total matching products.
        let count_sql = format!("SELECT COUNT(*) AS c FROM products{where_clause}");
        let total = self.timed_count(&count_sql, &mut traces)?;

        // 2. Paginated products.
        let list_sql = format!(
            "SELECT id, sku, name, category_id, brand, price_cents, stock, in_stock, rating_tenths \
             FROM products{where_clause} ORDER BY {order_by} LIMIT {limit} OFFSET {offset}"
        );
        let t0 = Instant::now();
        let rs = self.db.query(&list_sql)?;
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        traces.push(QueryTrace {
            sql: list_sql,
            ms,
            rows: rs.len(),
        });

        let mut items = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            let cat_id = row.get_i64("category_id")?.unwrap_or(0);
            let cat_name = CATEGORIES
                .iter()
                .find(|(id, _, _)| *id == cat_id)
                .map_or("Other", |(_, _, n)| *n);
            items.push(json!({
                "id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "category_id": cat_id,
                "category_name": cat_name,
                "brand": row.get_str("brand")?,
                "price_cents": row.get_i64("price_cents")?,
                "stock": row.get_i64("stock")?,
                "in_stock": row.get_bool("in_stock")?,
                "rating_tenths": row.get_i64("rating_tenths")?,
            }));
        }

        // 3. Facet counts (category, brand, in_stock) over the active filter.
        let cat_sql = format!(
            "SELECT category_id, COUNT(*) AS c FROM products{where_clause} GROUP BY category_id ORDER BY category_id ASC"
        );
        let t0 = Instant::now();
        let cat_rs = self.db.query(&cat_sql)?;
        traces.push(QueryTrace {
            sql: cat_sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: cat_rs.len(),
        });
        let mut cat_facets = Vec::with_capacity(cat_rs.len());
        for row in cat_rs.iter() {
            let cid = row.get_i64("category_id")?.unwrap_or(0);
            let cname = CATEGORIES
                .iter()
                .find(|(id, _, _)| *id == cid)
                .map_or("Other", |(_, _, n)| *n);
            cat_facets.push(json!({
                "id": cid,
                "name": cname,
                "count": row.get_i64("c")?.unwrap_or(0),
            }));
        }

        let brand_sql = format!(
            "SELECT brand, COUNT(*) AS c FROM products{where_clause} GROUP BY brand ORDER BY c DESC"
        );
        let t0 = Instant::now();
        let brand_rs = self.db.query(&brand_sql)?;
        traces.push(QueryTrace {
            sql: brand_sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: brand_rs.len(),
        });
        let mut brand_facets = Vec::with_capacity(brand_rs.len());
        for row in brand_rs.iter() {
            brand_facets.push(json!({
                "brand": row.get_str("brand")?.unwrap_or(""),
                "count": row.get_i64("c")?.unwrap_or(0),
            }));
        }

        Ok(json!({
            "total": total,
            "page": page,
            "limit": limit,
            "items": items,
            "facets": {
                "categories": cat_facets,
                "brands": brand_facets,
            },
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Fetches a single product by PK and records a `view` event in [`EventStore`].
    pub fn get_product(&self, product_id: i64, user_id: u64) -> Result<Option<serde_json::Value>> {
        let mut traces = Vec::new();
        let sql = format!(
            "SELECT id, sku, name, category_id, brand, price_cents, stock, in_stock, rating_tenths \
             FROM products WHERE id = {product_id}"
        );
        let t0 = Instant::now();
        let rs = self.db.query(&sql)?;
        traces.push(QueryTrace {
            sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: rs.len(),
        });
        if rs.is_empty() {
            return Ok(None);
        }
        let row = rs.row(0);
        let cat_id = row.get_i64("category_id")?.unwrap_or(0);
        let cat_name = CATEGORIES
            .iter()
            .find(|(id, _, _)| *id == cat_id)
            .map_or("Other", |(_, _, n)| *n);

        let te = Instant::now();
        let _ = self.events.mark("view", self.current_week, user_id)?;
        traces.push(QueryTrace {
            sql: format!(
                "EventStore::mark('view', week={}, user_id={user_id})",
                self.current_week
            ),
            ms: te.elapsed().as_secs_f64() * 1_000.0,
            rows: 1,
        });

        Ok(Some(json!({
            "product": {
                "id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "category_id": cat_id,
                "category_name": cat_name,
                "brand": row.get_str("brand")?,
                "price_cents": row.get_i64("price_cents")?,
                "stock": row.get_i64("stock")?,
                "in_stock": row.get_bool("in_stock")?,
                "rating_tenths": row.get_i64("rating_tenths")?,
            },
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
            rows: usize::from(added),
        };
        Ok(json!({
            "ok": true,
            "added": added,
            "queries": [trace.to_json()],
        }))
    }

    /// Transactional multi-table checkout: verifies stock, decrements `products.stock`, inserts
    /// `orders` + `order_items`, commits atomically, and records `purchase` in [`EventStore`].
    ///
    /// Returns `Ok(Err(message))` on business validation failure (e.g. insufficient stock or
    /// unknown product) after rolling back the transaction.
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
            rows: line_details.len() + 1,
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
            rows: 1,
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
        let rs = self.db.query(&sql)?;
        traces.push(QueryTrace {
            sql,
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: rs.len(),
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
        let status_rs = self.db.query(status_sql)?;
        traces.push(QueryTrace {
            sql: status_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: status_rs.len(),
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
        let cat_rs = self.db.query(cat_sql)?;
        traces.push(QueryTrace {
            sql: cat_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: cat_rs.len(),
        });
        let mut by_category = Vec::new();
        for row in cat_rs.iter() {
            by_category.push(json!({
                "category": row.get_str("category")?.unwrap_or(""),
                "units": row.get_i64("units")?.unwrap_or(0),
                "revenue_cents": row.get_i64("revenue_cents")?.unwrap_or(0),
            }));
        }

        // 3. Top 10 best-selling products (JOIN + GROUP BY + ORDER BY + LIMIT).
        let top_sql = "SELECT p.id, p.name, p.brand, SUM(oi.qty) AS units, \
                       SUM(oi.line_total_cents) AS revenue_cents \
                       FROM order_items oi \
                       JOIN products p ON p.id = oi.product_id \
                       GROUP BY p.id, p.name, p.brand \
                       ORDER BY revenue_cents DESC \
                       LIMIT 10";
        let t0 = Instant::now();
        let top_rs = self.db.query(top_sql)?;
        traces.push(QueryTrace {
            sql: top_sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            rows: top_rs.len(),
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
            rows: 4,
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
            rows: cohort_tbl.rows.len(),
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
                    rows: total_rows,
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
                    rows: 1,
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
            rows: 1,
        });
        Ok(val)
    }
}

fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn build_product_where(f: &ProductFilter) -> String {
    let mut conds: Vec<String> = Vec::new();
    if let Some(cid) = f.category_id {
        conds.push(format!("category_id = {cid}"));
    }
    if let Some(ref b) = f.brand
        && !b.is_empty()
    {
        conds.push(format!("brand = '{}'", sql_escape(b)));
    }
    if let Some(in_stock) = f.in_stock {
        conds.push(format!("in_stock = {in_stock}"));
    }
    if let Some(min_p) = f.min_price_cents {
        conds.push(format!("price_cents >= {min_p}"));
    }
    if let Some(max_p) = f.max_price_cents {
        conds.push(format!("price_cents <= {max_p}"));
    }
    if let Some(ref q) = f.q
        && !q.is_empty()
    {
        conds.push(format!("name LIKE '%{}%'", sql_escape(q)));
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
