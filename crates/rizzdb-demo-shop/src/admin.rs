//! Complete e-shop operational workflows and administration backend:
//! persistent cart, full order lifecycle with stock release and audit trail,
//! warehouse inventory ledger, shipment logistics, product reviews with moderation,
//! user/role management, and real-time zero-ETL admin HTAP analytics.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Expr, FacetQuery, Order, Result, Value};
use serde_json::json;

use crate::seed::{BRANDS, CARRIERS, CATEGORIES, WAREHOUSES};
use crate::shop::{QueryTrace, ShopApp, sql_escape};

/// Editable fields for `PATCH /api/customers/:id`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AdminUserUpdate<'a> {
    /// Updated full name in `users.name`.
    pub name: Option<&'a str>,
    /// Updated email address in `users.email`.
    pub email: Option<&'a str>,
    /// Updated city in `users.city`.
    pub city: Option<&'a str>,
    /// Updated role (`customer` | `staff` | `admin`) in `user_profiles.role`.
    pub role: Option<&'a str>,
    /// Updated account status (`active` | `suspended`) in `user_profiles.status`.
    pub status: Option<&'a str>,
    /// Updated loyalty tier (`bronze` | `silver` | `gold` | `platinum`).
    pub loyalty_tier: Option<&'a str>,
    /// Updated shipping street address in `user_profiles.address`.
    pub address: Option<&'a str>,
    /// Updated 2-letter country code in `user_profiles.country`.
    pub country: Option<&'a str>,
}

/// Editable fields for `PATCH /api/products/:id`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AdminProductUpdate<'a> {
    /// Updated SKU code.
    pub sku: Option<&'a str>,
    /// Updated product title.
    pub name: Option<&'a str>,
    /// Updated category ID (`1..=8`).
    pub category_id: Option<i64>,
    /// Updated brand / manufacturer name.
    pub brand: Option<&'a str>,
    /// Updated finish / color name.
    pub color: Option<&'a str>,
    /// Updated warranty in months (`0..=120`).
    pub warranty_months: Option<i64>,
    /// Updated price in cents (`> 0`).
    pub price_cents: Option<i64>,
    /// Updated searchable tags.
    pub tags: Option<&'a str>,
    /// Updated category-specific JSON specification object.
    pub specs: Option<&'a serde_json::Value>,
    /// Optional delta applied to `products.stock` and appended to `inventory_movements`.
    pub stock_delta: Option<i64>,
    /// Warehouse ID used for the inventory movement when `stock_delta` is non-zero.
    pub warehouse_id: i64,
    /// Audit reason recorded in `inventory_movements`.
    pub reason: &'a str,
}

fn is_storefront_session(session_id: &str) -> bool {
    !session_id.is_empty() && !session_id.starts_with("order_")
}

fn funnel_stage_from_key(stage_key: &str) -> Option<usize> {
    match stage_key {
        "page_view" => Some(0),
        "explore" => Some(1),
        "product_view" => Some(2),
        "add_to_cart" => Some(3),
        "purchase" => Some(4),
        _ => None,
    }
}

/// Valid order lifecycle transitions enforced by [`ShopApp::admin_transition_order`].
pub fn allowed_next_statuses(current: &str) -> &'static [&'static str] {
    match current {
        "pending" => &["paid", "cancelled"],
        "paid" => &["packed", "shipped", "cancelled"],
        "packed" => &["shipped", "cancelled"],
        "shipped" => &["delivered", "returned"],
        "delivered" => &["returned"],
        _ => &[],
    }
}

fn now_ms() -> i64 {
    (crate::otel::now_unix_ns() / 1_000_000) as i64
}

fn carrier_prefix(carrier: &str) -> &'static str {
    match carrier {
        "DHL Express" => "DHL",
        "UPS Standard" => "UPS",
        "DPD Parcel" => "DPD",
        _ => "FDX",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorMode<T> {
    First,
    After(T),
    Before(T),
}

impl<T> CursorMode<T> {
    pub(crate) fn is_after(&self) -> bool {
        matches!(self, Self::After(_))
    }

    pub(crate) fn is_before(&self) -> bool {
        matches!(self, Self::Before(_))
    }
}

pub(crate) fn parse_i64_cursor(after: Option<&str>, before: Option<&str>) -> CursorMode<i64> {
    if let Some(v) = after.and_then(|s| s.trim().parse::<i64>().ok()) {
        CursorMode::After(v)
    } else if let Some(v) = before.and_then(|s| s.trim().parse::<i64>().ok()) {
        CursorMode::Before(v)
    } else {
        CursorMode::First
    }
}

pub(crate) fn parse_i64_pair_cursor(
    after: Option<&str>,
    before: Option<&str>,
) -> CursorMode<(i64, i64)> {
    let parse_pair = |s: &str| -> Option<(i64, i64)> {
        let (a, b) = s.trim().split_once('_')?;
        Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?))
    };
    if let Some(v) = after.and_then(parse_pair) {
        CursorMode::After(v)
    } else if let Some(v) = before.and_then(parse_pair) {
        CursorMode::Before(v)
    } else {
        CursorMode::First
    }
}

fn parse_stock_id_cursor(after: Option<&str>, before: Option<&str>) -> CursorMode<(i64, i64)> {
    parse_i64_pair_cursor(after, before)
}

/// Parses a featured-sort cursor (`"{in_stock_bucket}_{rating_tenths}_{id}"`), where
/// `in_stock_bucket` is `1` (in stock) or `0` (out of stock).
pub(crate) fn parse_featured_cursor(
    after: Option<&str>,
    before: Option<&str>,
) -> CursorMode<(bool, i64, i64)> {
    let parse_triple = |s: &str| -> Option<(bool, i64, i64)> {
        let mut parts = s.trim().split('_');
        let bucket = match parts.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let rating = parts.next()?.parse::<i64>().ok()?;
        let id = parts.next()?.parse::<i64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some((bucket, rating, id))
    };
    if let Some(v) = after.and_then(parse_triple) {
        CursorMode::After(v)
    } else if let Some(v) = before.and_then(parse_triple) {
        CursorMode::Before(v)
    } else {
        CursorMode::First
    }
}

pub(crate) fn parse_rank_cursor(after: Option<&str>, before: Option<&str>) -> CursorMode<usize> {
    let parse_rank = |s: &str| -> Option<usize> { s.trim().strip_prefix("r_")?.parse().ok() };
    if let Some(v) = after.and_then(parse_rank) {
        CursorMode::After(v)
    } else if let Some(v) = before.and_then(parse_rank) {
        CursorMode::Before(v)
    } else {
        CursorMode::First
    }
}

/// Computes row display order and `(has_more, has_prev)` from a `LIMIT (lim + 1)` keyset query.
pub(crate) fn cursor_row_order(
    row_count: usize,
    lim: usize,
    total: usize,
    is_after: bool,
    is_before: bool,
) -> (Vec<usize>, bool, bool) {
    let had_extra = row_count > lim;
    let take = row_count.min(lim);
    let indices: Vec<usize> = if is_before {
        (0..take).rev().collect()
    } else {
        (0..take).collect()
    };
    let (has_more, has_prev) = if is_before {
        let hp = had_extra;
        let hm = !indices.is_empty() && (hp || total > indices.len());
        (hm, hp)
    } else if is_after {
        (had_extra, !indices.is_empty())
    } else {
        (had_extra, false)
    };
    (indices, has_more, has_prev)
}

fn join_where(conds: &[String]) -> String {
    if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    }
}

impl ShopApp {
    fn timed_query(&self, sql: &str, traces: &mut Vec<QueryTrace>) -> Result<rizzdb::QueryRows> {
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(sql));
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let start_unix_ns = crate::otel::unix_ns_at(t0);
        let (rs, stats) = match res {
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
        let trace = QueryTrace {
            sql: sql.to_owned(),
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
        Ok(rs)
    }

    /// Snapshot-pinned read query helper that records its [`QueryTrace`] into the caller's local
    /// `traces` vector without touching thread-local OTel request context (safe inside
    /// `std::thread::scope`; the request thread flushes traces in deterministic order on join).
    fn timed_query_at_local(
        &self,
        ts: rizzdb::Timestamp,
        sql: &str,
        traces: &mut Vec<QueryTrace>,
    ) -> Result<rizzdb::QueryRows> {
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_at_with_stats(ts, sql));
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let start_unix_ns = crate::otel::unix_ns_at(t0);
        let (rs, stats) = match res {
            Ok(ok) => ok,
            Err(e) => {
                traces.push(QueryTrace {
                    sql: sql.to_owned(),
                    ms,
                    start_unix_ns,
                    profile: Some(profile),
                    plan: Some(format!("ERROR: {e}")),
                    ..Default::default()
                });
                return Err(e);
            }
        };
        traces.push(QueryTrace {
            sql: sql.to_owned(),
            ms,
            start_unix_ns,
            profile: Some(profile),
            rows: rs.len(),
            plan: Some(stats.plan),
            rows_fetched: Some(stats.rows_fetched),
            ordered_entries_asked: Some(stats.ordered_entries_asked),
        });
        Ok(rs)
    }

    // ==================== AUTOMATIC DEMO CUSTOMER SESSION ====================

    /// Resolves a demo shopper account directly from RizzDB: if `requested_id` exists in
    /// `users`, returns that customer; otherwise selects a pseudo-random existing customer
    /// who has order history so the shopper sees realistic orders without typing a user ID.
    pub fn session_customer(&self, requested_id: Option<i64>) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        if let Some(uid) = requested_id.filter(|&id| id > 0) {
            let rs = self.timed_query(
                &format!("SELECT id, name, email, city FROM users WHERE id = {uid} LIMIT 1"),
                &mut traces,
            )?;
            if !rs.is_empty() {
                let r = rs.row(0);
                return Ok(json!({
                    "customer": {
                        "id": r.get_i64("id")?,
                        "name": r.get_str("name")?,
                        "email": r.get_str("email")?,
                        "city": r.get_str("city")?,
                    },
                    "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
                }));
            }
        }

        // Pick a pseudo-random existing customer with at least one order.
        let max_ord_rs = self.timed_query(
            "SELECT id FROM orders ORDER BY id DESC LIMIT 1",
            &mut traces,
        )?;
        let mut picked_uid: Option<i64> = None;
        if let Some(max_oid) = max_ord_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("id").ok().flatten())
            && max_oid > 0
        {
            let seed = crate::otel::now_unix_ns() as i64;
            let probe = (seed.unsigned_abs() as i64 % max_oid) + 1;
            let ord_rs = self.timed_query(
                &format!(
                    "SELECT id, user_id FROM orders WHERE id >= {probe} ORDER BY id ASC LIMIT 1"
                ),
                &mut traces,
            )?;
            picked_uid = ord_rs
                .iter()
                .next()
                .and_then(|r| r.get_i64("user_id").ok().flatten());
        }

        let user_sql = if let Some(uid) = picked_uid {
            format!("SELECT id, name, email, city FROM users WHERE id = {uid} LIMIT 1")
        } else {
            "SELECT id, name, email, city FROM users ORDER BY id ASC LIMIT 1".to_owned()
        };
        let rs = self.timed_query(&user_sql, &mut traces)?;
        let customer = if rs.is_empty() {
            json!({"id": 1, "name": "Demo Customer", "email": "demo@rizzshop.dev", "city": "Prague"})
        } else {
            let r = rs.row(0);
            json!({
                "id": r.get_i64("id")?,
                "name": r.get_str("name")?,
                "email": r.get_str("email")?,
                "city": r.get_str("city")?,
            })
        };
        Ok(json!({
            "customer": customer,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    // ==================== PERSISTENT CART ====================

    /// Returns the persisted cart items for `user_id` joined with live product pricing and stock.
    pub fn get_cart(&self, user_id: i64) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let sql = format!(
            "SELECT ci.id, ci.product_id, ci.qty, p.sku, p.name, p.brand, \
                    p.price_cents, p.stock, p.in_stock \
             FROM cart_items ci \
             JOIN products p ON p.id = ci.product_id \
             WHERE ci.user_id = {user_id} \
             ORDER BY ci.id ASC"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut items = Vec::with_capacity(rs.len());
        let mut total_cents = 0i64;
        for row in rs.iter() {
            let qty = row.get_i64("qty")?.unwrap_or(0);
            let price = row.get_i64("price_cents")?.unwrap_or(0);
            let line = qty * price;
            total_cents += line;
            items.push(json!({
                "id": row.get_i64("product_id")?,
                "cart_item_id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "brand": row.get_str("brand")?,
                "price_cents": price,
                "qty": qty,
                "line_total_cents": line,
                "stock": row.get_i64("stock")?,
                "in_stock": row.get_bool("in_stock")?,
            }));
        }
        Ok(json!({
            "user_id": user_id,
            "items": items,
            "total_cents": total_cents,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Inserts, updates, or removes (`qty <= 0`) a persisted cart line for `user_id`.
    pub fn upsert_cart_item(
        &self,
        user_id: i64,
        product_id: i64,
        qty: i64,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let mut traces = Vec::new();
        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let prod_rs = conn.query(&format!(
            "SELECT id, stock FROM products WHERE id = {product_id}"
        ))?;
        if prod_rs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("product {product_id} not found")));
        }
        let stock = prod_rs.row(0).get_i64("stock")?.unwrap_or(0);
        if qty > stock {
            let _ = conn.rollback();
            return Ok(Err(format!(
                "requested qty {qty} exceeds available stock {stock}"
            )));
        }

        let existing = conn.query(&format!(
            "SELECT id FROM cart_items WHERE user_id = {user_id} AND product_id = {product_id}"
        ))?;
        let ts = now_ms();
        if qty <= 0 {
            if !existing.is_empty() {
                let cid = existing.row(0).get_i64("id")?.unwrap_or(0);
                let del = self.db.prepare("DELETE FROM cart_items WHERE id = $1")?;
                conn.execute_prepared(&del, &[Value::Int64(cid)])?;
            }
        } else if !existing.is_empty() {
            let cid = existing.row(0).get_i64("id")?.unwrap_or(0);
            let upd = self
                .db
                .prepare("UPDATE cart_items SET qty = $1, updated_at_ms = $2 WHERE id = $3")?;
            conn.execute_prepared(
                &upd,
                &[Value::Int64(qty), Value::Int64(ts), Value::Int64(cid)],
            )?;
        } else {
            let cid = self.next_cart_item_id.fetch_add(1, Ordering::Relaxed);
            let ins = self
                .db
                .prepare("INSERT INTO cart_items VALUES ($1, $2, $3, $4, $5)")?;
            conn.execute_prepared(
                &ins,
                &[
                    Value::Int64(cid),
                    Value::Int64(user_id),
                    Value::Int64(product_id),
                    Value::Int64(qty),
                    Value::Int64(ts),
                ],
            )?;
        }
        conn.commit()?;
        traces.push(QueryTrace {
            sql: format!(
                "UPSERT cart_items (user_id={user_id}, product_id={product_id}, qty={qty})"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 1,
            ..Default::default()
        });
        if qty > 0 {
            let uid = u64::try_from(user_id.max(1)).unwrap_or(1);
            let _ = self.events.mark("cart", self.current_week, uid);
        }
        let mut cart = self.get_cart(user_id)?;
        if let Some(arr) = cart
            .get_mut("queries")
            .and_then(serde_json::Value::as_array_mut)
        {
            for t in traces {
                arr.insert(0, t.to_json());
            }
        }
        Ok(Ok(cart))
    }

    // ==================== ORDER DETAIL & CUSTOMER CANCELLATION ====================

    /// Full order detail: header, customer, line items, shipment tracking, and audit timeline.
    pub fn get_order_detail(&self, order_id: i64) -> Result<Option<serde_json::Value>> {
        let mut traces = Vec::new();
        let ord_sql = format!(
            "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, o.created_at_ms, \
                    u.name AS user_name, u.email AS user_email, u.city AS user_city \
             FROM orders o \
             JOIN users u ON u.id = o.user_id \
             WHERE o.id = {order_id}"
        );
        let ord_rs = self.timed_query(&ord_sql, &mut traces)?;
        if ord_rs.is_empty() {
            return Ok(None);
        }
        let r = ord_rs.row(0);
        let status = r.get_str("status")?.unwrap_or("paid").to_owned();

        let items_sql = format!(
            "SELECT oi.id, oi.product_id, oi.qty, oi.unit_price_cents, oi.line_total_cents, \
                    p.sku, p.name AS product_name, p.brand \
             FROM order_items oi \
             JOIN products p ON p.id = oi.product_id \
             WHERE oi.order_id = {order_id} \
             ORDER BY oi.id ASC"
        );
        let items_rs = self.timed_query(&items_sql, &mut traces)?;
        let mut items = Vec::with_capacity(items_rs.len());
        for row in items_rs.iter() {
            items.push(json!({
                "id": row.get_i64("id")?,
                "product_id": row.get_i64("product_id")?,
                "sku": row.get_str("sku")?,
                "product_name": row.get_str("product_name")?,
                "brand": row.get_str("brand")?,
                "qty": row.get_i64("qty")?,
                "unit_price_cents": row.get_i64("unit_price_cents")?,
                "line_total_cents": row.get_i64("line_total_cents")?,
            }));
        }

        let ship_sql = format!(
            "SELECT s.id, s.warehouse_id, s.carrier, s.tracking_no, s.status, \
                    s.shipped_at_ms, s.delivered_at_ms, s.updated_at_ms, \
                    w.code AS warehouse_code, w.name AS warehouse_name \
             FROM shipments s \
             JOIN warehouses w ON w.id = s.warehouse_id \
             WHERE s.order_id = {order_id} \
             ORDER BY s.id DESC LIMIT 1"
        );
        let ship_rs = self.timed_query(&ship_sql, &mut traces)?;
        let shipment = if ship_rs.is_empty() {
            serde_json::Value::Null
        } else {
            let sr = ship_rs.row(0);
            json!({
                "id": sr.get_i64("id")?,
                "warehouse_id": sr.get_i64("warehouse_id")?,
                "warehouse_code": sr.get_str("warehouse_code")?,
                "warehouse_name": sr.get_str("warehouse_name")?,
                "carrier": sr.get_str("carrier")?,
                "tracking_no": sr.get_str("tracking_no")?,
                "status": sr.get_str("status")?,
                "shipped_at_ms": sr.get_i64("shipped_at_ms")?,
                "delivered_at_ms": sr.get_i64("delivered_at_ms")?,
                "updated_at_ms": sr.get_i64("updated_at_ms")?,
            })
        };

        let ev_sql = format!(
            "SELECT id, from_status, to_status, actor, note, created_at_ms \
             FROM order_events \
             WHERE order_id = {order_id} \
             ORDER BY id ASC"
        );
        let ev_rs = self.timed_query(&ev_sql, &mut traces)?;
        let mut events = Vec::with_capacity(ev_rs.len());
        for row in ev_rs.iter() {
            events.push(json!({
                "id": row.get_i64("id")?,
                "from_status": row.get_str("from_status")?,
                "to_status": row.get_str("to_status")?,
                "actor": row.get_str("actor")?,
                "note": row.get_str("note")?,
                "created_at_ms": row.get_i64("created_at_ms")?,
            }));
        }

        Ok(Some(json!({
            "order": {
                "id": r.get_i64("id")?,
                "user_id": r.get_i64("user_id")?,
                "user_name": r.get_str("user_name")?,
                "user_email": r.get_str("user_email")?,
                "user_city": r.get_str("user_city")?,
                "status": status,
                "total_cents": r.get_i64("total_cents")?,
                "week": r.get_i64("week")?,
                "created_at_ms": r.get_i64("created_at_ms")?,
                "allowed_transitions": allowed_next_statuses(&status),
            },
            "items": items,
            "shipment": shipment,
            "events": events,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    /// Customer self-service order cancellation (allowed before shipment; restores stock atomically).
    pub fn cancel_order_customer(
        &self,
        order_id: i64,
        user_id: i64,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let ord_rs = self.db.query(&format!(
            "SELECT user_id, status FROM orders WHERE id = {order_id}"
        ))?;
        if ord_rs.is_empty() {
            return Ok(Err(format!("order {order_id} not found")));
        }
        let owner = ord_rs.row(0).get_i64("user_id")?.unwrap_or(0);
        let st = ord_rs.row(0).get_str("status")?.unwrap_or("");
        if owner != user_id {
            return Ok(Err(format!(
                "order {order_id} does not belong to customer #{user_id}"
            )));
        }
        if !matches!(st, "pending" | "paid") {
            return Ok(Err(format!(
                "order {order_id} in status '{st}' can no longer be self-cancelled"
            )));
        }
        self.admin_transition_order(
            order_id,
            "cancelled",
            &format!("customer:{user_id}"),
            "Cancelled by customer prior to fulfillment",
            None,
            None,
        )
    }

    // ==================== PRODUCT REVIEWS ====================

    /// Lists published reviews and rating histogram for `product_id` using keyset cursor
    /// pagination (`r.id DESC`, no `OFFSET`).
    pub fn list_product_reviews(
        &self,
        product_id: i64,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 50);
        let fetch_lim = lim + 1;

        let summary_sql = format!(
            "SELECT rating, COUNT(*) AS cnt \
             FROM reviews \
             WHERE product_id = {product_id} AND status = 'published' \
             GROUP BY rating"
        );
        let sum_rs = self.timed_query(&summary_sql, &mut traces)?;
        let mut hist = [0usize; 5];
        let mut total = 0usize;
        let mut sum_r = 0i64;
        for row in sum_rs.iter() {
            let rating = row.get_i64("rating")?.unwrap_or(5).clamp(1, 5);
            let cnt = usize::try_from(row.get_i64("cnt")?.unwrap_or(0)).unwrap_or(0);
            hist[(rating - 1) as usize] += cnt;
            total += cnt;
            sum_r += rating * (cnt as i64);
        }
        let avg = if total == 0 {
            0.0
        } else {
            ((sum_r as f64 / total as f64) * 10.0).round() / 10.0
        };

        let cursor = parse_i64_cursor(after, before);
        let mut conds = vec![
            format!("r.product_id = {product_id}"),
            "r.status = 'published'".to_owned(),
        ];
        let order_dir = match cursor {
            CursorMode::First => "DESC",
            CursorMode::After(id) => {
                conds.push(format!("r.id < {id}"));
                "DESC"
            }
            CursorMode::Before(id) => {
                conds.push(format!("r.id > {id}"));
                "ASC"
            }
        };
        let sql = format!(
            "SELECT r.id, r.product_id, r.user_id, r.rating, r.title, r.body, \
                    r.verified_purchase, r.status, r.created_at_ms, \
                    u.name AS user_name, u.city AS user_city \
             FROM reviews r \
             JOIN users u ON u.id = r.user_id \
             WHERE {} \
             ORDER BY r.id {order_dir} LIMIT {fetch_lim}",
            conds.join(" AND ")
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let (row_indices, has_more, has_prev) =
            cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
        let mut reviews = Vec::with_capacity(row_indices.len());
        let mut ids = Vec::with_capacity(row_indices.len());
        for idx in row_indices {
            let row = rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            let rating = row.get_i64("rating")?.unwrap_or(5).clamp(1, 5);
            ids.push(id);
            reviews.push(json!({
                "id": id,
                "product_id": row.get_i64("product_id")?,
                "user_id": row.get_i64("user_id")?,
                "user_name": row.get_str("user_name")?,
                "user_city": row.get_str("user_city")?,
                "rating": rating,
                "title": row.get_str("title")?,
                "body": row.get_str("body")?,
                "verified_purchase": row.get_bool("verified_purchase")?,
                "created_at_ms": row.get_i64("created_at_ms")?,
            }));
        }
        let next_cursor = if has_more {
            ids.last().map(ToString::to_string)
        } else {
            None
        };
        let prev_cursor = if has_prev {
            ids.first().map(ToString::to_string)
        } else {
            None
        };
        Ok(json!({
            "product_id": product_id,
            "total": total,
            "count": total,
            "limit": lim,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "avg_rating": avg,
            "histogram": {
                "5": hist[4],
                "4": hist[3],
                "3": hist[2],
                "2": hist[1],
                "1": hist[0],
            },
            "reviews": reviews,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Submits a new product review and atomically updates `products.rating_tenths`.
    pub fn submit_product_review(
        &self,
        product_id: i64,
        user_id: i64,
        rating: i64,
        title: &str,
        body: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if !(1..=5).contains(&rating) {
            return Ok(Err("rating must be between 1 and 5".to_owned()));
        }
        let title = title.trim();
        let body = body.trim();
        if title.is_empty() || body.is_empty() {
            return Ok(Err("review title and body are required".to_owned()));
        }
        let mut traces = Vec::new();
        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let prod_rs = conn.query(&format!("SELECT id FROM products WHERE id = {product_id}"))?;
        if prod_rs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("product {product_id} not found")));
        }

        // Check whether the user has purchased this product in a non-cancelled order.
        let ver_rs = conn.query(&format!(
            "SELECT oi.id FROM order_items oi \
             JOIN orders o ON o.id = oi.order_id \
             WHERE o.user_id = {user_id} AND oi.product_id = {product_id} \
               AND o.status != 'cancelled' \
             LIMIT 1"
        ))?;
        let verified = !ver_rs.is_empty();

        let rev_id = self.next_review_id.fetch_add(1, Ordering::Relaxed);
        let ts = now_ms();
        let ins = self
            .db
            .prepare("INSERT INTO reviews VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")?;
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(rev_id),
                Value::Int64(product_id),
                Value::Int64(user_id),
                Value::Int64(rating),
                Value::text(title),
                Value::text(body),
                Value::Bool(verified),
                Value::text("published"),
                Value::Int64(ts),
            ],
        )?;

        let new_rating_tenths = self.recompute_product_rating_in_tx(&mut conn, product_id)?;
        conn.commit()?;
        let _ = self.track_product_event(
            &format!("user_{user_id}"),
            user_id,
            "review_submit",
            &format!("/p/{product_id}"),
            0,
            product_id,
            0,
            &json!({"rating": rating, "verified": verified}).to_string(),
        );
        traces.push(QueryTrace {
            sql: format!(
                "BEGIN; INSERT reviews ({rev_id}) + UPDATE products.rating_tenths={new_rating_tenths}; COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        });
        Ok(Ok(json!({
            "review_id": rev_id,
            "product_id": product_id,
            "user_id": user_id,
            "rating": rating,
            "verified_purchase": verified,
            "status": "published",
            "new_rating_tenths": new_rating_tenths,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    fn recompute_product_rating_in_tx(
        &self,
        conn: &mut rizzdb::Connection,
        product_id: i64,
    ) -> Result<i64> {
        let agg = conn.query(&format!(
            "SELECT COUNT(*) AS cnt, SUM(rating) AS total \
             FROM reviews \
             WHERE product_id = {product_id} AND status = 'published'"
        ))?;
        let cnt = agg.row(0).get_i64("cnt")?.unwrap_or(0);
        let total = agg.row(0).get_i64("total")?.unwrap_or(0);
        let rating_tenths = if cnt > 0 {
            ((total * 10 + cnt / 2) / cnt).clamp(10, 50)
        } else {
            40
        };
        let upd = self
            .db
            .prepare("UPDATE products SET rating_tenths = $1 WHERE id = $2")?;
        conn.execute_prepared(
            &upd,
            &[Value::Int64(rating_tenths), Value::Int64(product_id)],
        )?;
        Ok(rating_tenths)
    }

    // ==================== ADMIN OVERVIEW (ZERO-ETL HTAP) ====================

    /// Real-time executive administration dashboard read directly from transactional tables.
    pub fn admin_overview(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();

        let status_rs = self.timed_query(
            "SELECT status, COUNT(*) AS cnt, SUM(total_cents) AS rev \
             FROM orders GROUP BY status ORDER BY cnt DESC",
            &mut traces,
        )?;
        let mut orders_by_status = Vec::new();
        let mut total_orders = 0i64;
        let mut active_revenue_cents = 0i64;
        let mut pending_fulfillment = 0i64;
        for row in status_rs.iter() {
            let st = row.get_str("status")?.unwrap_or("");
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            let rev = row.get_i64("rev")?.unwrap_or(0);
            total_orders += cnt;
            if !matches!(st, "cancelled" | "returned") {
                active_revenue_cents += rev;
            }
            if matches!(st, "pending" | "paid" | "packed") {
                pending_fulfillment += cnt;
            }
            orders_by_status.push(json!({"status": st, "orders": cnt, "revenue_cents": rev}));
        }

        let wh_rs = self.timed_query(
            "SELECT w.id, w.code, w.name, w.city, w.country, \
                    COUNT(s.id) AS shipments \
             FROM warehouses w \
             LEFT JOIN shipments s ON s.warehouse_id = w.id \
             GROUP BY w.id, w.code, w.name, w.city, w.country \
             ORDER BY w.id ASC",
            &mut traces,
        )?;
        let mut warehouses = Vec::new();
        for row in wh_rs.iter() {
            warehouses.push(json!({
                "id": row.get_i64("id")?,
                "code": row.get_str("code")?,
                "name": row.get_str("name")?,
                "city": row.get_str("city")?,
                "country": row.get_str("country")?,
                "shipments": row.get_i64("shipments")?.unwrap_or(0),
            }));
        }

        let carrier_rs = self.timed_query(
            "SELECT carrier, status, COUNT(*) AS cnt \
             FROM shipments \
             GROUP BY carrier, status \
             ORDER BY cnt DESC",
            &mut traces,
        )?;
        let mut carrier_map: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
        let mut total_shipments = 0i64;
        let mut in_transit_shipments = 0i64;
        for row in carrier_rs.iter() {
            let carrier = row.get_str("carrier")?.unwrap_or("").to_owned();
            let st = row.get_str("status")?.unwrap_or("").to_owned();
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            total_shipments += cnt;
            if matches!(st.as_str(), "in_transit" | "out_for_delivery") {
                in_transit_shipments += cnt;
            }
            *carrier_map
                .entry(carrier)
                .or_default()
                .entry(st)
                .or_insert(0) += cnt;
        }
        let carriers: Vec<serde_json::Value> = carrier_map
            .into_iter()
            .map(|(carrier, by_st)| {
                let tot: i64 = by_st.values().sum();
                let delivered = by_st.get("delivered").copied().unwrap_or(0);
                json!({
                    "carrier": carrier,
                    "total": tot,
                    "delivered": delivered,
                    "in_transit": by_st.get("in_transit").copied().unwrap_or(0)
                        + by_st.get("out_for_delivery").copied().unwrap_or(0),
                    "by_status": by_st,
                })
            })
            .collect();

        let low_rs = self.timed_query(
            "SELECT id, sku, name, brand, stock, price_cents \
             FROM products \
             WHERE stock <= 10 \
             ORDER BY stock ASC, id ASC \
             LIMIT 15",
            &mut traces,
        )?;
        let mut low_stock_items = Vec::new();
        for row in low_rs.iter() {
            low_stock_items.push(json!({
                "id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "brand": row.get_str("brand")?,
                "stock": row.get_i64("stock")?,
                "price_cents": row.get_i64("price_cents")?,
            }));
        }
        let low_cnt_rs = self.timed_query(
            "SELECT COUNT(*) AS c FROM products WHERE stock <= 10",
            &mut traces,
        )?;
        let low_stock_count = low_cnt_rs.row(0).get_i64("c")?.unwrap_or(0);

        let rev_rs = self.timed_query(
            "SELECT status, COUNT(*) AS cnt, SUM(rating) AS sum_r \
             FROM reviews GROUP BY status ORDER BY cnt DESC",
            &mut traces,
        )?;
        let mut review_counts = BTreeMap::new();
        let mut pub_cnt = 0i64;
        let mut pub_sum = 0i64;
        for row in rev_rs.iter() {
            let st = row.get_str("status")?.unwrap_or("").to_owned();
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            let sum_r = row.get_i64("sum_r")?.unwrap_or(0);
            if st == "published" {
                pub_cnt = cnt;
                pub_sum = sum_r;
            }
            review_counts.insert(st, cnt);
        }
        let avg_review_rating = if pub_cnt > 0 {
            ((pub_sum as f64 / pub_cnt as f64) * 100.0).round() / 100.0
        } else {
            0.0
        };

        let users_rs = self.timed_query(
            "SELECT role, status, COUNT(*) AS cnt \
             FROM user_profiles GROUP BY role, status ORDER BY cnt DESC",
            &mut traces,
        )?;
        let mut total_users = 0i64;
        let mut user_breakdown = Vec::new();
        for row in users_rs.iter() {
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            total_users += cnt;
            user_breakdown.push(json!({
                "role": row.get_str("role")?,
                "status": row.get_str("status")?,
                "count": cnt,
            }));
        }

        Ok(json!({
            "kpis": {
                "total_orders": total_orders,
                "active_revenue_cents": active_revenue_cents,
                "pending_fulfillment": pending_fulfillment,
                "total_shipments": total_shipments,
                "in_transit_shipments": in_transit_shipments,
                "low_stock_skus": low_stock_count,
                "pending_reviews": review_counts.get("pending").copied().unwrap_or(0),
                "avg_review_rating": avg_review_rating,
                "total_users": total_users,
            },
            "orders_by_status": orders_by_status,
            "warehouses": warehouses,
            "carriers": carriers,
            "low_stock_items": low_stock_items,
            "review_counts": review_counts,
            "user_breakdown": user_breakdown,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    // ==================== ADMIN USERS & ROLES ====================

    /// Lists users joined with `user_profiles` and lifetime order totals using keyset pagination.
    #[allow(clippy::too_many_arguments)]
    pub fn admin_list_users(
        &self,
        role: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        online: bool,
        event: Option<&str>,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let cursor = parse_i64_cursor(after, before);
        let mut conds = Vec::new();
        if let Some(r) = role.filter(|s| !s.is_empty()) {
            conds.push(format!("up.role = '{}'", sql_escape(r)));
        }
        if let Some(s) = status.filter(|s| !s.is_empty()) {
            conds.push(format!("up.status = '{}'", sql_escape(s)));
        }
        if let Some(search) = q.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(uid) = search.parse::<i64>() {
                conds.push(format!("u.id = {uid}"));
            } else {
                let pat = sql_escape(search);
                conds.push(format!(
                    "(u.name LIKE '%{pat}%' OR u.email LIKE '%{pat}%' OR u.city LIKE '%{pat}%')"
                ));
            }
        }
        let event_key = event.map(str::trim).filter(|s| !s.is_empty());
        let mut event_matched_uids: Option<BTreeSet<i64>> = None;
        if online || event_key.is_some() {
            let cutoff = from_ms.unwrap_or_else(|| {
                if online {
                    now_ms() - 300_000
                } else {
                    now_ms() - 7 * 86_400_000
                }
            });
            // Fulfillment `order_*` events always record `user_id = 0`, and `track_product_event`
            // normalizes blank session IDs to `"anon"`, so `user_id > 0` alone excludes them
            // without reading or decompressing the `session_id` text column.
            let mut ev_conds = vec![
                format!("created_at_ms >= {cutoff}"),
                "user_id > 0".to_owned(),
            ];
            if let Some(to) = to_ms {
                ev_conds.push(format!("created_at_ms < {to}"));
            }
            if let Some(ek) = event_key {
                match funnel_stage_from_key(ek) {
                    Some(0) => ev_conds.push(
                        "event_type IN ('page_view', 'category_select', 'filter_apply', \
                         'search', 'sort_change', 'product_view', 'add_to_cart', 'purchase')"
                            .to_owned(),
                    ),
                    Some(1) => ev_conds.push(
                        "event_type IN ('category_select', 'filter_apply', 'search', \
                         'sort_change', 'product_view', 'add_to_cart', 'purchase')"
                            .to_owned(),
                    ),
                    Some(2) => ev_conds.push(
                        "event_type IN ('product_view', 'add_to_cart', 'purchase')".to_owned(),
                    ),
                    Some(3) => {
                        ev_conds.push("event_type IN ('add_to_cart', 'purchase')".to_owned());
                    }
                    Some(4) => ev_conds.push("event_type = 'purchase'".to_owned()),
                    Some(_) | None => {
                        ev_conds.push(format!("event_type = '{}'", sql_escape(ek)));
                    }
                }
            }
            let ev_sql = format!(
                "SELECT user_id \
                 FROM product_events{} \
                 GROUP BY user_id",
                join_where(&ev_conds)
            );
            let ev_rs = self.timed_query(&ev_sql, &mut traces)?;
            let mut matched_uids: BTreeSet<i64> = BTreeSet::new();
            for row in ev_rs.iter() {
                if let Some(uid) = row.get_i64("user_id")?
                    && uid > 0
                {
                    matched_uids.insert(uid);
                }
            }
            if !conds.is_empty() && !matched_uids.is_empty() {
                let filter_where = join_where(&conds);
                let u_sql = format!(
                    "SELECT u.id FROM users u \
                     JOIN user_profiles up ON up.user_id = u.id{filter_where}"
                );
                let u_rs = self.timed_query(&u_sql, &mut traces)?;
                let mut filtered_uids: BTreeSet<i64> = BTreeSet::new();
                for row in u_rs.iter() {
                    if let Some(uid) = row.get_i64("id")?
                        && matched_uids.contains(&uid)
                    {
                        filtered_uids.insert(uid);
                    }
                }
                matched_uids = filtered_uids;
            }
            event_matched_uids = Some(matched_uids);
        }

        let (rs, total, row_indices, has_more, has_prev) =
            if let Some(matched_uids) = event_matched_uids {
                let total = matched_uids.len();
                if total == 0 {
                    return Ok(json!({
                        "limit": lim,
                        "total": 0,
                        "has_more": false,
                        "has_prev": false,
                        "next_cursor": serde_json::Value::Null,
                        "prev_cursor": serde_json::Value::Null,
                        "customers": [],
                        "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
                    }));
                }
                let fetch_lim = lim + 1;
                let (page_ids, order_dir): (Vec<i64>, &str) = match cursor {
                    CursorMode::First => (
                        matched_uids.iter().copied().take(fetch_lim).collect(),
                        "ASC",
                    ),
                    CursorMode::After(id) => (
                        matched_uids
                            .range((Bound::Excluded(id), Bound::Unbounded))
                            .copied()
                            .take(fetch_lim)
                            .collect(),
                        "ASC",
                    ),
                    CursorMode::Before(id) => (
                        matched_uids
                            .range((Bound::Unbounded, Bound::Excluded(id)))
                            .rev()
                            .copied()
                            .take(fetch_lim)
                            .collect(),
                        "DESC",
                    ),
                };
                if page_ids.is_empty() {
                    return Ok(json!({
                        "limit": lim,
                        "total": total,
                        "has_more": false,
                        "has_prev": cursor.is_after(),
                        "next_cursor": serde_json::Value::Null,
                        "prev_cursor": serde_json::Value::Null,
                        "customers": [],
                        "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
                    }));
                }
                let in_list: Vec<String> = page_ids.iter().map(ToString::to_string).collect();
                let sql = format!(
                    "SELECT u.id, u.email, u.name, u.city, u.signup_week, \
                            up.role, up.status, up.loyalty_tier, up.country, up.address \
                     FROM users u \
                     JOIN user_profiles up ON up.user_id = u.id \
                     WHERE u.id IN ({}) \
                     ORDER BY u.id {order_dir}",
                    in_list.join(", ")
                );
                let rs = self.timed_query(&sql, &mut traces)?;
                let (indices, has_more, has_prev) =
                    cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
                (rs, total, indices, has_more, has_prev)
            } else {
                let where_clause = join_where(&conds);
                let cnt_sql = format!(
                    "SELECT COUNT(*) AS cnt FROM users u \
                     JOIN user_profiles up ON up.user_id = u.id{where_clause}"
                );
                let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
                let total = cnt_rs
                    .iter()
                    .next()
                    .and_then(|r| r.get_i64("cnt").ok().flatten())
                    .unwrap_or(0)
                    .max(0) as usize;

                let mut page_conds = conds;
                let order_dir = match cursor {
                    CursorMode::First => "ASC",
                    CursorMode::After(id) => {
                        page_conds.push(format!("u.id > {id}"));
                        "ASC"
                    }
                    CursorMode::Before(id) => {
                        page_conds.push(format!("u.id < {id}"));
                        "DESC"
                    }
                };
                let page_where = join_where(&page_conds);
                let fetch_lim = lim + 1;
                let sql = format!(
                    "SELECT u.id, u.email, u.name, u.city, u.signup_week, \
                            up.role, up.status, up.loyalty_tier, up.country, up.address \
                     FROM users u \
                     JOIN user_profiles up ON up.user_id = u.id{page_where} \
                     ORDER BY u.id {order_dir} LIMIT {fetch_lim}"
                );
                let rs = self.timed_query(&sql, &mut traces)?;
                let (indices, has_more, has_prev) =
                    cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
                (rs, total, indices, has_more, has_prev)
            };

        let mut ids = Vec::with_capacity(row_indices.len());
        for &idx in &row_indices {
            if let Some(id) = rs.row(idx).get_i64("id")? {
                ids.push(id);
            }
        }
        let mut spend: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        if !ids.is_empty() {
            let in_list: Vec<String> = ids.iter().map(ToString::to_string).collect();
            let agg_sql = format!(
                "SELECT user_id, COUNT(*) AS cnt, SUM(total_cents) AS rev \
                 FROM orders \
                 WHERE user_id IN ({}) AND status != 'cancelled' \
                 GROUP BY user_id",
                in_list.join(", ")
            );
            let agg_rs = self.timed_query(&agg_sql, &mut traces)?;
            for row in agg_rs.iter() {
                let uid = row.get_i64("user_id")?.unwrap_or(0);
                let cnt = row.get_i64("cnt")?.unwrap_or(0);
                let rev = row.get_i64("rev")?.unwrap_or(0);
                spend.insert(uid, (cnt, rev));
            }
        }

        let mut users = Vec::with_capacity(row_indices.len());
        let mut first_id: Option<i64> = None;
        let mut last_id: Option<i64> = None;
        for &idx in &row_indices {
            let row = rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            if first_id.is_none() {
                first_id = Some(id);
            }
            last_id = Some(id);
            let (order_count, lifetime_cents) = spend.get(&id).copied().unwrap_or((0, 0));
            users.push(json!({
                "id": id,
                "email": row.get_str("email")?,
                "name": row.get_str("name")?,
                "city": row.get_str("city")?,
                "country": row.get_str("country")?,
                "address": row.get_str("address")?,
                "signup_week": row.get_i64("signup_week")?,
                "role": row.get_str("role")?,
                "status": row.get_str("status")?,
                "loyalty_tier": row.get_str("loyalty_tier")?,
                "order_count": order_count,
                "lifetime_spend_cents": lifetime_cents,
            }));
        }
        let next_cursor = if has_more {
            last_id.map(|id| id.to_string())
        } else {
            None
        };
        let prev_cursor = if has_prev {
            first_id.map(|id| id.to_string())
        } else {
            None
        };
        Ok(json!({
            "limit": lim,
            "total": total,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "customers": users,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Updates a customer's profile fields in `users` and `user_profiles` atomically.
    pub fn admin_update_user(
        &self,
        user_id: i64,
        patch: &AdminUserUpdate<'_>,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if let Some(r) = patch.role
            && !matches!(r, "customer" | "staff" | "admin")
        {
            return Ok(Err(format!("invalid role '{r}'")));
        }
        if let Some(s) = patch.status
            && !matches!(s, "active" | "suspended")
        {
            return Ok(Err(format!("invalid status '{s}'")));
        }
        if let Some(t) = patch.loyalty_tier
            && !matches!(t, "bronze" | "silver" | "gold" | "platinum")
        {
            return Ok(Err(format!("invalid loyalty_tier '{t}'")));
        }

        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let u_cur = conn.query(&format!(
            "SELECT name, email, city FROM users WHERE id = {user_id}"
        ))?;
        let p_cur = conn.query(&format!(
            "SELECT role, status, loyalty_tier, address, country FROM user_profiles WHERE user_id = {user_id}"
        ))?;
        if u_cur.is_empty() || p_cur.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("user {user_id} not found")));
        }
        let ur = u_cur.row(0);
        let pr = p_cur.row(0);

        let new_name = match patch.name.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                let _ = conn.rollback();
                return Ok(Err("customer name cannot be empty".to_owned()));
            }
            None => ur.get_str("name")?.unwrap_or("").to_owned(),
        };
        let new_email = match patch.email.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                let _ = conn.rollback();
                return Ok(Err("customer email cannot be empty".to_owned()));
            }
            None => ur.get_str("email")?.unwrap_or("").to_owned(),
        };
        let new_city = match patch.city.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                let _ = conn.rollback();
                return Ok(Err("customer city cannot be empty".to_owned()));
            }
            None => ur.get_str("city")?.unwrap_or("").to_owned(),
        };
        let new_role = patch
            .role
            .unwrap_or(pr.get_str("role")?.unwrap_or("customer"))
            .to_owned();
        let new_status = patch
            .status
            .unwrap_or(pr.get_str("status")?.unwrap_or("active"))
            .to_owned();
        let new_tier = patch
            .loyalty_tier
            .unwrap_or(pr.get_str("loyalty_tier")?.unwrap_or("bronze"))
            .to_owned();
        let new_address = patch
            .address
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    pr.get_str("address")
                        .ok()
                        .flatten()
                        .unwrap_or("")
                        .to_owned()
                },
                ToOwned::to_owned,
            );
        let new_country = patch
            .country
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    pr.get_str("country")
                        .ok()
                        .flatten()
                        .unwrap_or("")
                        .to_owned()
                },
                ToOwned::to_owned,
            );

        let upd_u = self
            .db
            .prepare("UPDATE users SET name = $1, email = $2, city = $3 WHERE id = $4")?;
        conn.execute_prepared(
            &upd_u,
            &[
                Value::text(&new_name),
                Value::text(&new_email),
                Value::text(&new_city),
                Value::Int64(user_id),
            ],
        )?;
        let upd_p = self.db.prepare(
            "UPDATE user_profiles SET role = $1, status = $2, loyalty_tier = $3, address = $4, country = $5 WHERE user_id = $6",
        )?;
        conn.execute_prepared(
            &upd_p,
            &[
                Value::text(&new_role),
                Value::text(&new_status),
                Value::text(&new_tier),
                Value::text(&new_address),
                Value::text(&new_country),
                Value::Int64(user_id),
            ],
        )?;
        conn.commit()?;
        let trace = QueryTrace {
            sql: format!(
                "BEGIN; UPDATE users ({user_id}); UPDATE user_profiles ({user_id}); COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        };
        Ok(Ok(json!({
            "user_id": user_id,
            "name": new_name,
            "email": new_email,
            "city": new_city,
            "country": new_country,
            "address": new_address,
            "role": new_role,
            "status": new_status,
            "loyalty_tier": new_tier,
            "queries": [trace.to_json()],
        })))
    }

    // ==================== ADMIN ORDERS & FULL LIFECYCLE ====================

    /// Lists orders for the admin console with customer name, shipment summary, timestamp, and next actions.
    #[allow(clippy::too_many_arguments)]
    pub fn admin_list_orders(
        &self,
        status: Option<&str>,
        user_id: Option<i64>,
        q: Option<&str>,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let cursor = parse_i64_cursor(after, before);
        let mut conds = Vec::new();
        if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
            if st == "active" {
                conds.push("o.status != 'cancelled'".to_owned());
            } else {
                let parts: Vec<String> = st
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("'{}'", sql_escape(s)))
                    .collect();
                if parts.len() == 1 {
                    conds.push(format!("o.status = {}", parts[0]));
                } else if parts.len() > 1 {
                    conds.push(format!("o.status IN ({})", parts.join(", ")));
                }
            }
        }
        if let Some(uid) = user_id {
            conds.push(format!("o.user_id = {uid}"));
        }
        if let Some(from) = from_ms {
            conds.push(format!("o.created_at_ms >= {from}"));
        }
        if let Some(to) = to_ms {
            conds.push(format!("o.created_at_ms < {to}"));
        }
        let mut empty_search = false;
        if let Some(raw_q) = q.map(str::trim).filter(|s| !s.is_empty()) {
            let trimmed = raw_q.strip_prefix('#').unwrap_or(raw_q);
            if let Ok(oid) = trimmed.parse::<i64>() {
                conds.push(format!("(o.id = {oid} OR o.user_id = {oid})"));
            } else if raw_q.to_ascii_uppercase().starts_with("RZ-") {
                let esc = sql_escape(raw_q);
                let ship_rs = self.timed_query(
                    &format!(
                        "SELECT order_id FROM shipments WHERE tracking_no LIKE '%{esc}%' LIMIT 50"
                    ),
                    &mut traces,
                )?;
                let mut oids = Vec::new();
                for row in ship_rs.iter() {
                    if let Some(oid) = row.get_i64("order_id")? {
                        oids.push(oid.to_string());
                    }
                }
                if oids.is_empty() {
                    empty_search = true;
                } else {
                    conds.push(format!("o.id IN ({})", oids.join(", ")));
                }
            } else {
                let esc = sql_escape(raw_q);
                let u_rs = self.timed_query(
                    &format!(
                        "SELECT id FROM users WHERE name LIKE '%{esc}%' OR email LIKE '%{esc}%' OR city LIKE '%{esc}%' LIMIT 50"
                    ),
                    &mut traces,
                )?;
                let mut uids = Vec::new();
                for row in u_rs.iter() {
                    if let Some(uid) = row.get_i64("id")? {
                        uids.push(uid.to_string());
                    }
                }
                if uids.is_empty() {
                    empty_search = true;
                } else {
                    conds.push(format!("o.user_id IN ({})", uids.join(", ")));
                }
            }
        }

        if empty_search {
            return Ok(json!({
                "limit": lim,
                "total": 0,
                "total_revenue_cents": 0,
                "has_more": false,
                "has_prev": false,
                "next_cursor": serde_json::Value::Null,
                "prev_cursor": serde_json::Value::Null,
                "orders": [],
                "warehouses": WAREHOUSES.iter().map(|&(id, code, name, city, country)| json!({
                    "id": id, "code": code, "name": name, "city": city, "country": country
                })).collect::<Vec<_>>(),
                "carriers": CARRIERS,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        let where_clause = join_where(&conds);
        let cnt_sql = format!(
            "SELECT COUNT(*) AS cnt, SUM(o.total_cents) AS rev FROM orders o{where_clause}"
        );
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let cnt_row = cnt_rs.iter().next();
        let total = cnt_row
            .as_ref()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let total_revenue_cents = cnt_row
            .as_ref()
            .and_then(|r| r.get_i64("rev").ok().flatten())
            .unwrap_or(0);

        let mut page_conds = conds;
        let order_dir = match cursor {
            CursorMode::First => "DESC",
            CursorMode::After(id) => {
                page_conds.push(format!("o.id < {id}"));
                "DESC"
            }
            CursorMode::Before(id) => {
                page_conds.push(format!("o.id > {id}"));
                "ASC"
            }
        };
        let page_where = join_where(&page_conds);
        let fetch_lim = lim + 1;
        let sql = format!(
            "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, o.created_at_ms, \
                    u.name AS user_name, u.city AS user_city \
             FROM orders o \
             JOIN users u ON u.id = o.user_id{page_where} \
             ORDER BY o.id {order_dir} LIMIT {fetch_lim}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let (row_indices, has_more, has_prev) =
            cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
        let mut order_ids = Vec::with_capacity(row_indices.len());
        for &idx in &row_indices {
            if let Some(id) = rs.row(idx).get_i64("id")? {
                order_ids.push(id);
            }
        }
        let mut shipments_by_order: BTreeMap<i64, serde_json::Value> = BTreeMap::new();
        if !order_ids.is_empty() {
            let in_list: Vec<String> = order_ids.iter().map(ToString::to_string).collect();
            let ship_sql = format!(
                "SELECT id, order_id, carrier, tracking_no, status, warehouse_id \
                 FROM shipments WHERE order_id IN ({})",
                in_list.join(", ")
            );
            let ship_rs = self.timed_query(&ship_sql, &mut traces)?;
            for row in ship_rs.iter() {
                let oid = row.get_i64("order_id")?.unwrap_or(0);
                let wh_id = row.get_i64("warehouse_id")?.unwrap_or(1);
                let wh_code = WAREHOUSES
                    .iter()
                    .find(|w| w.0 == wh_id)
                    .map_or("PRG-1", |w| w.1);
                shipments_by_order.insert(
                    oid,
                    json!({
                        "id": row.get_i64("id")?,
                        "carrier": row.get_str("carrier")?,
                        "tracking_no": row.get_str("tracking_no")?,
                        "status": row.get_str("status")?,
                        "warehouse_id": wh_id,
                        "warehouse_code": wh_code,
                    }),
                );
            }
        }
        let mut orders = Vec::with_capacity(row_indices.len());
        let mut first_id: Option<i64> = None;
        let mut last_id: Option<i64> = None;
        for &idx in &row_indices {
            let row = rs.row(idx);
            let oid = row.get_i64("id")?.unwrap_or(0);
            if first_id.is_none() {
                first_id = Some(oid);
            }
            last_id = Some(oid);
            let st = row.get_str("status")?.unwrap_or("paid");
            orders.push(json!({
                "id": oid,
                "user_id": row.get_i64("user_id")?,
                "user_name": row.get_str("user_name")?,
                "user_city": row.get_str("user_city")?,
                "status": st,
                "total_cents": row.get_i64("total_cents")?,
                "week": row.get_i64("week")?,
                "created_at_ms": row.get_i64("created_at_ms")?.unwrap_or(0),
                "shipment": shipments_by_order.get(&oid).cloned().unwrap_or(serde_json::Value::Null),
                "allowed_transitions": allowed_next_statuses(st),
            }));
        }
        let next_cursor = if has_more {
            last_id.map(|id| id.to_string())
        } else {
            None
        };
        let prev_cursor = if has_prev {
            first_id.map(|id| id.to_string())
        } else {
            None
        };
        Ok(json!({
            "limit": lim,
            "total": total,
            "total_revenue_cents": total_revenue_cents,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "orders": orders,
            "warehouses": WAREHOUSES.iter().map(|&(id, code, name, city, country)| json!({
                "id": id, "code": code, "name": name, "city": city, "country": country
            })).collect::<Vec<_>>(),
            "carriers": CARRIERS,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Transitions an order through its fulfillment lifecycle in one ACID transaction:
    /// updates `orders.status`, records `order_events`, creates/updates `shipments`, and
    /// restores `products.stock` + inserts `inventory_movements` on cancellation or return.
    pub fn admin_transition_order(
        &self,
        order_id: i64,
        to_status: &str,
        actor: &str,
        note: &str,
        warehouse_id: Option<i64>,
        carrier: Option<&str>,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let mut traces = Vec::new();
        let t0 = Instant::now();
        let ts = now_ms();
        let mut conn = self.db.connect();
        conn.begin()?;

        let ord_rs = conn.query(&format!(
            "SELECT id, status FROM orders WHERE id = {order_id}"
        ))?;
        if ord_rs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("order {order_id} not found")));
        }
        let from_status = ord_rs.row(0).get_str("status")?.unwrap_or("").to_owned();
        if !allowed_next_statuses(&from_status).contains(&to_status) {
            let _ = conn.rollback();
            return Ok(Err(format!(
                "invalid order transition: '{from_status}' -> '{to_status}'"
            )));
        }

        let upd_ord = self
            .db
            .prepare("UPDATE orders SET status = $1 WHERE id = $2")?;
        conn.execute_prepared(&upd_ord, &[Value::text(to_status), Value::Int64(order_id)])?;

        // Restore inventory on cancellation or return.
        let mut stock_restored_units = 0i64;
        if matches!(to_status, "cancelled" | "returned")
            && !matches!(from_status.as_str(), "cancelled" | "returned")
        {
            let items_rs = conn.query(&format!(
                "SELECT product_id, qty FROM order_items WHERE order_id = {order_id}"
            ))?;
            let mut restores = Vec::with_capacity(items_rs.len());
            for row in items_rs.iter() {
                restores.push((
                    row.get_i64("product_id")?.unwrap_or(0),
                    row.get_i64("qty")?.unwrap_or(0),
                ));
            }
            let upd_prod = self
                .db
                .prepare("UPDATE products SET stock = $1, in_stock = $2 WHERE id = $3")?;
            let ins_mov = self
                .db
                .prepare("INSERT INTO inventory_movements VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
            let reason = if to_status == "cancelled" {
                "order_cancelled"
            } else {
                "customer_return"
            };
            for (pid, qty) in restores {
                let prs = conn.query(&format!("SELECT stock FROM products WHERE id = {pid}"))?;
                if !prs.is_empty() {
                    let cur_stock = prs.row(0).get_i64("stock")?.unwrap_or(0);
                    let new_stock = cur_stock + qty;
                    conn.execute_prepared(
                        &upd_prod,
                        &[
                            Value::Int64(new_stock),
                            Value::Bool(new_stock > 0),
                            Value::Int64(pid),
                        ],
                    )?;
                    let mov_id = self.next_movement_id.fetch_add(1, Ordering::Relaxed);
                    let wh = warehouse_id
                        .unwrap_or_else(|| (pid % WAREHOUSES.len() as i64) + 1)
                        .clamp(1, WAREHOUSES.len() as i64);
                    conn.execute_prepared(
                        &ins_mov,
                        &[
                            Value::Int64(mov_id),
                            Value::Int64(pid),
                            Value::Int64(wh),
                            Value::Int64(qty),
                            Value::text(reason),
                            Value::Int64(order_id),
                            Value::Int64(ts),
                        ],
                    )?;
                    stock_restored_units += qty;
                }
            }
        }

        // Create or synchronize shipment on packed / shipped / delivered.
        let mut shipment_id_out: Option<i64> = None;
        if matches!(to_status, "packed" | "shipped" | "delivered") {
            let ship_rs = conn.query(&format!(
                "SELECT id, shipped_at_ms FROM shipments WHERE order_id = {order_id} ORDER BY id DESC LIMIT 1"
            ))?;
            let ship_status = match to_status {
                "packed" => "label_created",
                "shipped" => "in_transit",
                _ => "delivered",
            };
            if ship_rs.is_empty() {
                let sid = self.next_shipment_id.fetch_add(1, Ordering::Relaxed);
                let wh = warehouse_id
                    .unwrap_or_else(|| (order_id % WAREHOUSES.len() as i64) + 1)
                    .clamp(1, WAREHOUSES.len() as i64);
                let car = carrier
                    .filter(|c| CARRIERS.contains(c))
                    .unwrap_or(CARRIERS[(order_id as usize) % CARRIERS.len()]);
                let tracking = format!("RZ-{}-{order_id:07}", carrier_prefix(car));
                let shipped_ms = if to_status == "packed" { 0 } else { ts };
                let delivered_ms = if to_status == "delivered" { ts } else { 0 };
                let ins_ship = self
                    .db
                    .prepare("INSERT INTO shipments VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")?;
                conn.execute_prepared(
                    &ins_ship,
                    &[
                        Value::Int64(sid),
                        Value::Int64(order_id),
                        Value::Int64(wh),
                        Value::text(car),
                        Value::text(&tracking),
                        Value::text(ship_status),
                        Value::Int64(shipped_ms),
                        Value::Int64(delivered_ms),
                        Value::Int64(ts),
                    ],
                )?;
                shipment_id_out = Some(sid);
            } else {
                let sid = ship_rs.row(0).get_i64("id")?.unwrap_or(0);
                let prev_shipped = ship_rs.row(0).get_i64("shipped_at_ms")?.unwrap_or(0);
                let shipped_ms = if prev_shipped > 0 {
                    prev_shipped
                } else if to_status == "packed" {
                    0
                } else {
                    ts
                };
                let delivered_ms = if to_status == "delivered" { ts } else { 0 };
                let upd_ship = self.db.prepare(
                    "UPDATE shipments SET status = $1, shipped_at_ms = $2, delivered_at_ms = $3, updated_at_ms = $4 WHERE id = $5",
                )?;
                conn.execute_prepared(
                    &upd_ship,
                    &[
                        Value::text(ship_status),
                        Value::Int64(shipped_ms),
                        Value::Int64(delivered_ms),
                        Value::Int64(ts),
                        Value::Int64(sid),
                    ],
                )?;
                shipment_id_out = Some(sid);
            }
        }

        let ev_id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        let ins_ev = self
            .db
            .prepare("INSERT INTO order_events VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
        let actor_str = if actor.trim().is_empty() {
            "admin"
        } else {
            actor.trim()
        };
        let note_str = if note.trim().is_empty() {
            format!("Status changed from {from_status} to {to_status}")
        } else {
            note.trim().to_owned()
        };
        conn.execute_prepared(
            &ins_ev,
            &[
                Value::Int64(ev_id),
                Value::Int64(order_id),
                Value::text(&from_status),
                Value::text(to_status),
                Value::text(actor_str),
                Value::text(&note_str),
                Value::Int64(ts),
            ],
        )?;
        conn.commit()?;

        let ev_name = match to_status {
            "packed" => "order_packed",
            "shipped" => "order_shipped",
            "delivered" => "order_delivered",
            "cancelled" => "order_cancelled",
            "returned" => "order_returned",
            _ => "order_updated",
        };
        let _ = self.track_product_event(
            &format!("order_{order_id}"),
            0,
            ev_name,
            "/admin/orders",
            0,
            0,
            order_id,
            &json!({"from": from_status, "to": to_status, "actor": actor_str}).to_string(),
        );

        traces.push(QueryTrace {
            sql: format!(
                "BEGIN; UPDATE orders ({order_id}: {from_status} -> {to_status}) + order_events + stock/shipment sync; COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        });
        Ok(Ok(json!({
            "order_id": order_id,
            "from_status": from_status,
            "to_status": to_status,
            "stock_restored_units": stock_restored_units,
            "shipment_id": shipment_id_out,
            "allowed_transitions": allowed_next_statuses(to_status),
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    // ==================== ADMIN INVENTORY & WAREHOUSES ====================

    /// Lists warehouse summaries, product stock levels, and recent inventory movements.
    #[allow(clippy::too_many_arguments)]
    pub fn admin_inventory(
        &self,
        warehouse_id: Option<i64>,
        low_stock_only: bool,
        q: Option<&str>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
        mov_after: Option<&str>,
        mov_before: Option<&str>,
        mov_limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let p_cursor = parse_stock_id_cursor(after, before);
        let m_lim = mov_limit.clamp(1, 100);
        let m_cursor = parse_i64_cursor(mov_after, mov_before);

        let wh_rs = self.timed_query(
            "SELECT w.id, w.code, w.name, w.city, w.country, \
                    COUNT(m.id) AS movements, SUM(m.delta_qty) AS net_units \
             FROM warehouses w \
             LEFT JOIN inventory_movements m ON m.warehouse_id = w.id \
             GROUP BY w.id, w.code, w.name, w.city, w.country \
             ORDER BY w.id ASC",
            &mut traces,
        )?;
        let mut warehouses = Vec::new();
        for row in wh_rs.iter() {
            warehouses.push(json!({
                "id": row.get_i64("id")?,
                "code": row.get_str("code")?,
                "name": row.get_str("name")?,
                "city": row.get_str("city")?,
                "country": row.get_str("country")?,
                "movements": row.get_i64("movements")?.unwrap_or(0),
                "net_units": row.get_i64("net_units")?.unwrap_or(0),
            }));
        }

        let p_fetch_lim = lim + 1;
        let search_trimmed = q.map(str::trim).filter(|s| !s.is_empty());
        let fts_search = search_trimmed.filter(|s| s.parse::<i64>().is_err());

        let (total, p_rs) = if let Some(search) = fts_search {
            let cols = [
                "id",
                "sku",
                "name",
                "brand",
                "price_cents",
                "stock",
                "in_stock",
            ];
            let low_expr = low_stock_only.then(|| {
                Expr::le(
                    Expr::Column("stock".to_owned()),
                    Expr::Literal(Value::Int64(10)),
                )
            });
            let (cursor_expr, order_by): (Option<Expr>, &[(&str, Order)]) = match p_cursor {
                CursorMode::First => (None, &[("stock", Order::Asc), ("id", Order::Asc)]),
                CursorMode::After((st, id)) => (
                    Some(Expr::or(
                        Expr::gt(
                            Expr::Column("stock".to_owned()),
                            Expr::Literal(Value::Int64(st)),
                        ),
                        Expr::and(
                            Expr::eq(
                                Expr::Column("stock".to_owned()),
                                Expr::Literal(Value::Int64(st)),
                            ),
                            Expr::gt(
                                Expr::Column("id".to_owned()),
                                Expr::Literal(Value::Int64(id)),
                            ),
                        ),
                    )),
                    &[("stock", Order::Asc), ("id", Order::Asc)],
                ),
                CursorMode::Before((st, id)) => (
                    Some(Expr::or(
                        Expr::lt(
                            Expr::Column("stock".to_owned()),
                            Expr::Literal(Value::Int64(st)),
                        ),
                        Expr::and(
                            Expr::eq(
                                Expr::Column("stock".to_owned()),
                                Expr::Literal(Value::Int64(st)),
                            ),
                            Expr::lt(
                                Expr::Column("id".to_owned()),
                                Expr::Literal(Value::Int64(id)),
                            ),
                        ),
                    )),
                    &[("stock", Order::Desc), ("id", Order::Desc)],
                ),
            };
            let mut fq_total = FacetQuery::table("products").matching("idx_products_fts", search);
            if let Some(ref low) = low_expr {
                fq_total = fq_total.filter(low.clone());
            }
            let page_filter = match (low_expr, cursor_expr) {
                (Some(a), Some(b)) => Some(Expr::and(a, b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            let mut fq_page = FacetQuery::table("products").matching("idx_products_fts", search);
            if let Some(f) = page_filter {
                fq_page = fq_page.filter(f);
            }
            let total = if matches!(p_cursor, CursorMode::First) {
                None
            } else {
                let t0 = Instant::now();
                let (res, profile) =
                    rizzdb::profile::capture(|| self.db.facet_rows(&fq_total, &["id"], &[], 0, 0));
                let ms = t0.elapsed().as_secs_f64() * 1_000.0;
                let start_unix_ns = crate::otel::unix_ns_at(t0);
                let trace_sql =
                    format!("FACET COUNT products MATCHING idx_products_fts \"{search}\"");
                let (cnt, _) = match res {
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
                    rows: 1,
                    plan: Some("FacetRows (idx_products_fts)".to_owned()),
                    rows_fetched: Some(0),
                    ..Default::default()
                };
                crate::otel::push_request_trace(trace.to_json());
                traces.push(trace);
                Some(cnt)
            };
            let t0 = Instant::now();
            let (res, profile) = rizzdb::profile::capture(|| {
                self.db
                    .facet_rows(&fq_page, &cols, order_by, 0, p_fetch_lim)
            });
            let ms = t0.elapsed().as_secs_f64() * 1_000.0;
            let start_unix_ns = crate::otel::unix_ns_at(t0);
            let trace_sql = format!(
                "FACET ROWS products MATCHING idx_products_fts \"{search}\" ORDER BY stock, id LIMIT {p_fetch_lim}"
            );
            let (page_total, rs) = match res {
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
                plan: Some("FacetRows (idx_products_fts + idx_products_stock)".to_owned()),
                rows_fetched: Some(rs.len()),
                ..Default::default()
            };
            crate::otel::push_request_trace(trace.to_json());
            traces.push(trace);
            (total.unwrap_or(page_total), rs)
        } else {
            let mut p_conds = Vec::new();
            if low_stock_only {
                p_conds.push("stock <= 10".to_owned());
            }
            if let Some(search) = search_trimmed
                && let Ok(pid) = search.parse::<i64>()
            {
                p_conds.push(format!("id = {pid}"));
            }
            let p_where = join_where(&p_conds);
            let p_cnt_sql = format!("SELECT COUNT(*) AS cnt FROM products{p_where}");
            let p_cnt_rs = self.timed_query(&p_cnt_sql, &mut traces)?;
            let total = p_cnt_rs
                .iter()
                .next()
                .and_then(|r| r.get_i64("cnt").ok().flatten())
                .unwrap_or(0)
                .max(0) as usize;

            let mut p_page_conds = p_conds;
            let p_order = match p_cursor {
                CursorMode::First => "ORDER BY stock ASC, id ASC",
                CursorMode::After((st, id)) => {
                    p_page_conds.push(format!("(stock > {st} OR (stock = {st} AND id > {id}))"));
                    "ORDER BY stock ASC, id ASC"
                }
                CursorMode::Before((st, id)) => {
                    p_page_conds.push(format!("(stock < {st} OR (stock = {st} AND id < {id}))"));
                    "ORDER BY stock DESC, id DESC"
                }
            };
            let p_page_where = join_where(&p_page_conds);
            let p_sql = format!(
                "SELECT id, sku, name, brand, price_cents, stock, in_stock \
                 FROM products{p_page_where} \
                 {p_order} LIMIT {p_fetch_lim}"
            );
            let p_rs = self.timed_query(&p_sql, &mut traces)?;
            (total, p_rs)
        };
        let (p_indices, has_more, has_prev) = cursor_row_order(
            p_rs.len(),
            lim,
            total,
            p_cursor.is_after(),
            p_cursor.is_before(),
        );
        let mut products = Vec::with_capacity(p_indices.len());
        let mut p_first: Option<(i64, i64)> = None;
        let mut p_last: Option<(i64, i64)> = None;
        for &idx in &p_indices {
            let row = p_rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            let stock = row.get_i64("stock")?.unwrap_or(0);
            if p_first.is_none() {
                p_first = Some((stock, id));
            }
            p_last = Some((stock, id));
            products.push(json!({
                "id": id,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "brand": row.get_str("brand")?,
                "price_cents": row.get_i64("price_cents")?,
                "stock": stock,
                "in_stock": row.get_bool("in_stock")?,
            }));
        }
        let next_cursor = if has_more {
            p_last.map(|(st, id)| format!("{st}_{id}"))
        } else {
            None
        };
        let prev_cursor = if has_prev {
            p_first.map(|(st, id)| format!("{st}_{id}"))
        } else {
            None
        };

        let mut m_conds = Vec::new();
        if let Some(w) = warehouse_id {
            m_conds.push(format!("m.warehouse_id = {w}"));
        }
        let mov_where = join_where(&m_conds);
        let mov_cnt_sql = format!("SELECT COUNT(*) AS cnt FROM inventory_movements m{mov_where}");
        let mov_cnt_rs = self.timed_query(&mov_cnt_sql, &mut traces)?;
        let mov_total = mov_cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;

        let mut m_page_conds = m_conds;
        let m_order_dir = match m_cursor {
            CursorMode::First => "DESC",
            CursorMode::After(id) => {
                m_page_conds.push(format!("m.id < {id}"));
                "DESC"
            }
            CursorMode::Before(id) => {
                m_page_conds.push(format!("m.id > {id}"));
                "ASC"
            }
        };
        let mov_page_where = join_where(&m_page_conds);
        let m_fetch_lim = m_lim + 1;
        let mov_sql = format!(
            "SELECT m.id, m.product_id, m.warehouse_id, m.delta_qty, m.reason, \
                    m.ref_order_id, m.created_at_ms, p.sku, p.name AS product_name, \
                    w.code AS warehouse_code \
             FROM inventory_movements m \
             JOIN products p ON p.id = m.product_id \
             JOIN warehouses w ON w.id = m.warehouse_id{mov_page_where} \
             ORDER BY m.id {m_order_dir} LIMIT {m_fetch_lim}"
        );
        let mov_rs = self.timed_query(&mov_sql, &mut traces)?;
        let (m_indices, mov_has_more, mov_has_prev) = cursor_row_order(
            mov_rs.len(),
            m_lim,
            mov_total,
            m_cursor.is_after(),
            m_cursor.is_before(),
        );
        let mut movements = Vec::with_capacity(m_indices.len());
        let mut m_first: Option<i64> = None;
        let mut m_last: Option<i64> = None;
        for &idx in &m_indices {
            let row = mov_rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            if m_first.is_none() {
                m_first = Some(id);
            }
            m_last = Some(id);
            movements.push(json!({
                "id": id,
                "product_id": row.get_i64("product_id")?,
                "sku": row.get_str("sku")?,
                "product_name": row.get_str("product_name")?,
                "warehouse_id": row.get_i64("warehouse_id")?,
                "warehouse_code": row.get_str("warehouse_code")?,
                "delta_qty": row.get_i64("delta_qty")?,
                "reason": row.get_str("reason")?,
                "ref_order_id": row.get_i64("ref_order_id")?,
                "created_at_ms": row.get_i64("created_at_ms")?,
            }));
        }
        let mov_next_cursor = if mov_has_more {
            m_last.map(|id| id.to_string())
        } else {
            None
        };
        let mov_prev_cursor = if mov_has_prev {
            m_first.map(|id| id.to_string())
        } else {
            None
        };

        Ok(json!({
            "limit": lim,
            "total": total,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "mov_limit": m_lim,
            "mov_total": mov_total,
            "mov_has_more": mov_has_more,
            "mov_has_prev": mov_has_prev,
            "mov_next_cursor": mov_next_cursor,
            "mov_prev_cursor": mov_prev_cursor,
            "warehouses": warehouses,
            "products": products,
            "movements": movements,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Atomically adjusts product stock and appends an audit row to `inventory_movements`.
    pub fn admin_adjust_inventory(
        &self,
        product_id: i64,
        warehouse_id: i64,
        delta_qty: i64,
        reason: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if delta_qty == 0 {
            return Ok(Err("delta_qty must be non-zero".to_owned()));
        }
        let wh = warehouse_id.clamp(1, WAREHOUSES.len() as i64);
        let reason = if reason.trim().is_empty() {
            "manual_adjustment"
        } else {
            reason.trim()
        };

        let t0 = Instant::now();
        let ts = now_ms();
        let mut conn = self.db.connect();
        conn.begin()?;
        let prs = conn.query(&format!(
            "SELECT stock FROM products WHERE id = {product_id}"
        ))?;
        if prs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("product {product_id} not found")));
        }
        let cur_stock = prs.row(0).get_i64("stock")?.unwrap_or(0);
        let new_stock = cur_stock + delta_qty;
        if new_stock < 0 {
            let _ = conn.rollback();
            return Ok(Err(format!(
                "stock cannot go negative: current {cur_stock}, delta {delta_qty}"
            )));
        }
        let upd = self
            .db
            .prepare("UPDATE products SET stock = $1, in_stock = $2 WHERE id = $3")?;
        conn.execute_prepared(
            &upd,
            &[
                Value::Int64(new_stock),
                Value::Bool(new_stock > 0),
                Value::Int64(product_id),
            ],
        )?;
        let mov_id = self.next_movement_id.fetch_add(1, Ordering::Relaxed);
        let ins = self
            .db
            .prepare("INSERT INTO inventory_movements VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(mov_id),
                Value::Int64(product_id),
                Value::Int64(wh),
                Value::Int64(delta_qty),
                Value::text(reason),
                Value::Int64(0),
                Value::Int64(ts),
            ],
        )?;
        conn.commit()?;

        let trace = QueryTrace {
            sql: format!(
                "BEGIN; UPDATE products ({product_id}: stock {cur_stock} -> {new_stock}); INSERT inventory_movements ({mov_id}); COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        };
        Ok(Ok(json!({
            "movement_id": mov_id,
            "product_id": product_id,
            "warehouse_id": wh,
            "previous_stock": cur_stock,
            "new_stock": new_stock,
            "delta_qty": delta_qty,
            "reason": reason,
            "queries": [trace.to_json()],
        })))
    }

    // ==================== ADMIN LOGISTICS & SHIPMENTS ====================

    /// Lists shipments joined with warehouse and parent order summary.
    pub fn admin_list_shipments(
        &self,
        status: Option<&str>,
        carrier: Option<&str>,
        warehouse_id: Option<i64>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let cursor = parse_i64_cursor(after, before);
        let mut conds = Vec::new();
        if let Some(st) = status.filter(|s| !s.is_empty()) {
            conds.push(format!("s.status = '{}'", sql_escape(st)));
        }
        if let Some(car) = carrier.filter(|s| !s.is_empty()) {
            conds.push(format!("s.carrier = '{}'", sql_escape(car)));
        }
        if let Some(wh) = warehouse_id {
            conds.push(format!("s.warehouse_id = {wh}"));
        }
        let where_clause = join_where(&conds);
        let cnt_sql = format!("SELECT COUNT(*) AS cnt FROM shipments s{where_clause}");
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;

        let mut page_conds = conds;
        let order_dir = match cursor {
            CursorMode::First => "DESC",
            CursorMode::After(id) => {
                page_conds.push(format!("s.id < {id}"));
                "DESC"
            }
            CursorMode::Before(id) => {
                page_conds.push(format!("s.id > {id}"));
                "ASC"
            }
        };
        let page_where = join_where(&page_conds);
        let fetch_lim = lim + 1;
        let sql = format!(
            "SELECT s.id, s.order_id, s.warehouse_id, s.carrier, s.tracking_no, \
                    s.status, s.shipped_at_ms, s.delivered_at_ms, s.updated_at_ms, \
                    w.code AS warehouse_code, o.status AS order_status, o.total_cents \
             FROM shipments s \
             JOIN warehouses w ON w.id = s.warehouse_id \
             JOIN orders o ON o.id = s.order_id{page_where} \
             ORDER BY s.id {order_dir} LIMIT {fetch_lim}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let (row_indices, has_more, has_prev) =
            cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
        let mut shipments = Vec::with_capacity(row_indices.len());
        let mut first_id: Option<i64> = None;
        let mut last_id: Option<i64> = None;
        for &idx in &row_indices {
            let row = rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            if first_id.is_none() {
                first_id = Some(id);
            }
            last_id = Some(id);
            shipments.push(json!({
                "id": id,
                "order_id": row.get_i64("order_id")?,
                "warehouse_id": row.get_i64("warehouse_id")?,
                "warehouse_code": row.get_str("warehouse_code")?,
                "carrier": row.get_str("carrier")?,
                "tracking_no": row.get_str("tracking_no")?,
                "status": row.get_str("status")?,
                "order_status": row.get_str("order_status")?,
                "total_cents": row.get_i64("total_cents")?,
                "shipped_at_ms": row.get_i64("shipped_at_ms")?,
                "delivered_at_ms": row.get_i64("delivered_at_ms")?,
                "updated_at_ms": row.get_i64("updated_at_ms")?,
            }));
        }
        let next_cursor = if has_more {
            last_id.map(|id| id.to_string())
        } else {
            None
        };
        let prev_cursor = if has_prev {
            first_id.map(|id| id.to_string())
        } else {
            None
        };
        Ok(json!({
            "limit": lim,
            "total": total,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "shipments": shipments,
            "carriers": CARRIERS,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Updates shipment status and synchronizes parent order status + audit timeline atomically.
    pub fn admin_update_shipment(
        &self,
        shipment_id: i64,
        new_status: &str,
        actor: &str,
        note: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if !matches!(
            new_status,
            "label_created" | "in_transit" | "out_for_delivery" | "delivered" | "exception"
        ) {
            return Ok(Err(format!("invalid shipment status '{new_status}'")));
        }

        let t0 = Instant::now();
        let ts = now_ms();
        let mut conn = self.db.connect();
        conn.begin()?;

        let srs = conn.query(&format!(
            "SELECT id, order_id, status, shipped_at_ms, delivered_at_ms \
             FROM shipments WHERE id = {shipment_id}"
        ))?;
        if srs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("shipment {shipment_id} not found")));
        }
        let sr = srs.row(0);
        let order_id = sr.get_i64("order_id")?.unwrap_or(0);
        let prev_shipped = sr.get_i64("shipped_at_ms")?.unwrap_or(0);
        let prev_delivered = sr.get_i64("delivered_at_ms")?.unwrap_or(0);

        let shipped_ms = if prev_shipped > 0 {
            prev_shipped
        } else if matches!(new_status, "in_transit" | "out_for_delivery" | "delivered") {
            ts
        } else {
            0
        };
        let delivered_ms = if new_status == "delivered" {
            ts
        } else {
            prev_delivered
        };

        let upd_ship = self.db.prepare(
            "UPDATE shipments SET status = $1, shipped_at_ms = $2, delivered_at_ms = $3, updated_at_ms = $4 WHERE id = $5",
        )?;
        conn.execute_prepared(
            &upd_ship,
            &[
                Value::text(new_status),
                Value::Int64(shipped_ms),
                Value::Int64(delivered_ms),
                Value::Int64(ts),
                Value::Int64(shipment_id),
            ],
        )?;

        let ord_rs = conn.query(&format!("SELECT status FROM orders WHERE id = {order_id}"))?;
        let mut order_status = if ord_rs.is_empty() {
            String::new()
        } else {
            ord_rs.row(0).get_str("status")?.unwrap_or("").to_owned()
        };
        let target_order_status = match new_status {
            "in_transit" | "out_for_delivery"
                if matches!(order_status.as_str(), "paid" | "packed") =>
            {
                Some("shipped")
            }
            "delivered" if !matches!(order_status.as_str(), "cancelled" | "returned") => {
                Some("delivered")
            }
            _ => None,
        };
        if let Some(tos) = target_order_status
            && tos != order_status
        {
            let upd_ord = self
                .db
                .prepare("UPDATE orders SET status = $1 WHERE id = $2")?;
            conn.execute_prepared(&upd_ord, &[Value::text(tos), Value::Int64(order_id)])?;
            let ev_id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
            let ins_ev = self
                .db
                .prepare("INSERT INTO order_events VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
            let actor_str = if actor.trim().is_empty() {
                "logistics"
            } else {
                actor.trim()
            };
            let note_str = if note.trim().is_empty() {
                format!("Shipment #{shipment_id} updated to {new_status}")
            } else {
                note.trim().to_owned()
            };
            conn.execute_prepared(
                &ins_ev,
                &[
                    Value::Int64(ev_id),
                    Value::Int64(order_id),
                    Value::text(&order_status),
                    Value::text(tos),
                    Value::text(actor_str),
                    Value::text(&note_str),
                    Value::Int64(ts),
                ],
            )?;
            order_status = tos.to_owned();
        }
        conn.commit()?;
        if matches!(new_status, "in_transit" | "out_for_delivery" | "delivered") {
            let ev_name = if new_status == "delivered" {
                "order_delivered"
            } else {
                "order_shipped"
            };
            let _ = self.track_product_event(
                &format!("order_{order_id}"),
                0,
                ev_name,
                "/admin/logistics",
                0,
                0,
                order_id,
                &json!({"shipment_id": shipment_id, "shipment_status": new_status}).to_string(),
            );
        }

        let trace = QueryTrace {
            sql: format!(
                "BEGIN; UPDATE shipments ({shipment_id} -> {new_status}) + sync orders ({order_id} -> {order_status}); COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        };
        Ok(Ok(json!({
            "shipment_id": shipment_id,
            "order_id": order_id,
            "status": new_status,
            "order_status": order_status,
            "queries": [trace.to_json()],
        })))
    }

    // ==================== ADMIN REVIEWS MODERATION ====================

    /// Lists reviews for the moderation console joined with product & customer info.
    pub fn admin_list_reviews(
        &self,
        status: Option<&str>,
        min_rating: Option<i64>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let cursor = parse_i64_cursor(after, before);
        let mut conds = Vec::new();
        if let Some(st) = status.filter(|s| !s.is_empty()) {
            conds.push(format!("r.status = '{}'", sql_escape(st)));
        }
        if let Some(mr) = min_rating {
            conds.push(format!("r.rating >= {mr}"));
        }
        let where_clause = join_where(&conds);
        let cnt_sql = format!("SELECT COUNT(*) AS cnt FROM reviews r{where_clause}");
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;

        let mut page_conds = conds;
        let order_dir = match cursor {
            CursorMode::First => "DESC",
            CursorMode::After(id) => {
                page_conds.push(format!("r.id < {id}"));
                "DESC"
            }
            CursorMode::Before(id) => {
                page_conds.push(format!("r.id > {id}"));
                "ASC"
            }
        };
        let page_where = join_where(&page_conds);
        let fetch_lim = lim + 1;
        let sql = format!(
            "SELECT r.id, r.product_id, r.user_id, r.rating, r.title, r.body, \
                    r.verified_purchase, r.status, r.created_at_ms, \
                    p.sku, p.name AS product_name, u.name AS user_name \
             FROM reviews r \
             JOIN products p ON p.id = r.product_id \
             JOIN users u ON u.id = r.user_id{page_where} \
             ORDER BY r.id {order_dir} LIMIT {fetch_lim}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let (row_indices, has_more, has_prev) =
            cursor_row_order(rs.len(), lim, total, cursor.is_after(), cursor.is_before());
        let mut reviews = Vec::with_capacity(row_indices.len());
        let mut first_id: Option<i64> = None;
        let mut last_id: Option<i64> = None;
        for &idx in &row_indices {
            let row = rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            if first_id.is_none() {
                first_id = Some(id);
            }
            last_id = Some(id);
            reviews.push(json!({
                "id": id,
                "product_id": row.get_i64("product_id")?,
                "sku": row.get_str("sku")?,
                "product_name": row.get_str("product_name")?,
                "user_id": row.get_i64("user_id")?,
                "user_name": row.get_str("user_name")?,
                "rating": row.get_i64("rating")?,
                "title": row.get_str("title")?,
                "body": row.get_str("body")?,
                "verified_purchase": row.get_bool("verified_purchase")?,
                "status": row.get_str("status")?,
                "created_at_ms": row.get_i64("created_at_ms")?,
            }));
        }
        let next_cursor = if has_more {
            last_id.map(|id| id.to_string())
        } else {
            None
        };
        let prev_cursor = if has_prev {
            first_id.map(|id| id.to_string())
        } else {
            None
        };
        Ok(json!({
            "limit": lim,
            "total": total,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "reviews": reviews,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Moderates a review (`published` / `hidden` / `pending`) and recalculates product rating.
    pub fn admin_moderate_review(
        &self,
        review_id: i64,
        new_status: &str,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if !matches!(new_status, "published" | "hidden" | "pending") {
            return Ok(Err(format!("invalid review status '{new_status}'")));
        }
        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let rrs = conn.query(&format!(
            "SELECT product_id FROM reviews WHERE id = {review_id}"
        ))?;
        if rrs.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("review {review_id} not found")));
        }
        let product_id = rrs.row(0).get_i64("product_id")?.unwrap_or(0);
        let upd = self
            .db
            .prepare("UPDATE reviews SET status = $1 WHERE id = $2")?;
        conn.execute_prepared(&upd, &[Value::text(new_status), Value::Int64(review_id)])?;
        let rating_tenths = self.recompute_product_rating_in_tx(&mut conn, product_id)?;
        conn.commit()?;

        let trace = QueryTrace {
            sql: format!(
                "BEGIN; UPDATE reviews ({review_id} -> {new_status}) + recompute products({product_id}).rating_tenths={rating_tenths}; COMMIT"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 2,
            ..Default::default()
        };
        Ok(Ok(json!({
            "review_id": review_id,
            "product_id": product_id,
            "status": new_status,
            "new_rating_tenths": rating_tenths,
            "queries": [trace.to_json()],
        })))
    }

    // ==================== LIVE PRODUCT JOURNEY ANALYTICS ====================

    /// Appends a real storefront or fulfillment journey event into `product_events`.
    #[allow(clippy::too_many_arguments)]
    pub fn track_product_event(
        &self,
        session_id: &str,
        user_id: i64,
        event_type: &str,
        page_path: &str,
        category_id: i64,
        product_id: i64,
        order_id: i64,
        detail_json: &str,
    ) -> Result<serde_json::Value> {
        let ev = event_type.trim();
        let sess = if session_id.trim().is_empty() {
            "anon"
        } else {
            session_id.trim()
        };
        let path = if page_path.trim().is_empty() {
            "/"
        } else {
            page_path.trim()
        };
        let detail = if detail_json.trim().is_empty() {
            "{}"
        } else {
            detail_json.trim()
        };
        let id = self.next_prod_event_id.fetch_add(1, Ordering::Relaxed);
        let ts = now_ms();
        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let ins = self.db.prepare(
            "INSERT INTO product_events VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )?;
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(id),
                Value::text(sess),
                Value::Int64(user_id),
                Value::text(ev),
                Value::text(path),
                Value::Int64(category_id),
                Value::Int64(product_id),
                Value::Int64(order_id),
                Value::text(detail),
                Value::Int64(ts),
            ],
        )?;
        conn.commit()?;
        let trace = QueryTrace {
            sql: format!("INSERT INTO product_events ({id}, '{ev}', '{path}')"),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 1,
            ..Default::default()
        };
        Ok(json!({
            "ok": true,
            "id": id,
            "event_type": ev,
            "queries": [trace.to_json()],
        }))
    }

    /// Live product journey analytics computed directly over column-primary `product_events`.
    pub fn admin_product_analytics(&self) -> Result<serde_json::Value> {
        let mut traces = Vec::new();

        // 1. Event counts by type (SQL aggregation).
        let by_type_rs = self.timed_query(
            "SELECT event_type, COUNT(*) AS cnt \
             FROM product_events \
             GROUP BY event_type \
             ORDER BY cnt DESC",
            &mut traces,
        )?;
        let mut event_counts: BTreeMap<String, i64> = BTreeMap::new();
        let mut total_events = 0i64;
        for row in by_type_rs.iter() {
            let et = row.get_str("event_type")?.unwrap_or("").to_owned();
            let cnt = row.get_i64("cnt")?.unwrap_or(0);
            total_events += cnt;
            event_counts.insert(et, cnt);
        }

        // 2. Session-level journey funnel + top filters / sorts / searches.
        let sample_rs = self.timed_query(
            "SELECT id, session_id, user_id, event_type, page_path, category_id, \
                    product_id, order_id, detail_json, created_at_ms \
             FROM product_events \
             ORDER BY id DESC LIMIT 2000",
            &mut traces,
        )?;

        let mut all_sessions: BTreeSet<String> = BTreeSet::new();
        let mut step_sessions: [BTreeSet<String>; 7] = Default::default();
        let mut step_events: [i64; 7] = [0; 7];
        let mut top_filters: BTreeMap<String, i64> = BTreeMap::new();
        let mut top_sorts: BTreeMap<String, i64> = BTreeMap::new();
        let mut top_searches: BTreeMap<String, i64> = BTreeMap::new();
        let mut recent_stream: Vec<serde_json::Value> = Vec::with_capacity(40);

        for row in sample_rs.iter() {
            let id = row.get_i64("id")?.unwrap_or(0);
            let sess = row.get_str("session_id")?.unwrap_or("").to_owned();
            let uid = row.get_i64("user_id")?.unwrap_or(0);
            let et = row.get_str("event_type")?.unwrap_or("").to_owned();
            let path = row.get_str("page_path")?.unwrap_or("").to_owned();
            let cat_id = row.get_i64("category_id")?.unwrap_or(0);
            let prod_id = row.get_i64("product_id")?.unwrap_or(0);
            let ord_id = row.get_i64("order_id")?.unwrap_or(0);
            let detail_raw = row.get_str("detail_json")?.unwrap_or("{}");
            let ts_ms = row.get_i64("created_at_ms")?.unwrap_or(0);

            if !sess.is_empty() && !sess.starts_with("order_") {
                all_sessions.insert(sess.clone());
            }
            let detail: serde_json::Value =
                serde_json::from_str(detail_raw).unwrap_or_else(|_| json!({}));

            match et.as_str() {
                "page_view" => {
                    step_sessions[0].insert(sess.clone());
                    step_events[0] += 1;
                }
                "category_select" | "filter_apply" | "search" | "sort_change" => {
                    step_sessions[1].insert(sess.clone());
                    step_events[1] += 1;
                    if et == "filter_apply" {
                        let fk = detail
                            .get("filter")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("filter");
                        let fv = detail
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let key = if fv.is_empty() {
                            fk.to_owned()
                        } else {
                            format!("{fk}: {fv}")
                        };
                        *top_filters.entry(key).or_insert(0) += 1;
                    } else if et == "sort_change"
                        && let Some(sv) = detail.get("sort").and_then(serde_json::Value::as_str)
                    {
                        *top_sorts.entry(sv.to_owned()).or_insert(0) += 1;
                    } else if et == "search"
                        && let Some(qv) = detail.get("query").and_then(serde_json::Value::as_str)
                        && !qv.trim().is_empty()
                    {
                        *top_searches.entry(qv.trim().to_owned()).or_insert(0) += 1;
                    }
                }
                "product_view" => {
                    step_sessions[2].insert(sess.clone());
                    step_events[2] += 1;
                }
                "add_to_cart" => {
                    step_sessions[3].insert(sess.clone());
                    step_events[3] += 1;
                }
                "purchase" => {
                    step_sessions[4].insert(sess.clone());
                    step_events[4] += 1;
                }
                "order_shipped" => {
                    step_sessions[5].insert(sess.clone());
                    step_events[5] += 1;
                }
                "order_delivered" => {
                    step_sessions[6].insert(sess.clone());
                    step_events[6] += 1;
                }
                _ => {}
            }

            if recent_stream.len() < 40 {
                recent_stream.push(json!({
                    "id": id,
                    "session_id": sess,
                    "user_id": uid,
                    "event_type": et,
                    "page_path": path,
                    "category_id": cat_id,
                    "product_id": prod_id,
                    "order_id": ord_id,
                    "detail": detail,
                    "created_at_ms": ts_ms,
                }));
            }
        }

        let stage_names = [
            ("Page View", "page_view"),
            ("Explore (Filter / Search / Sort)", "explore"),
            ("Product View", "product_view"),
            ("Add to Cart", "add_to_cart"),
            ("Purchase", "purchase"),
            ("Order Shipped", "order_shipped"),
            ("Order Delivered", "order_delivered"),
        ];
        let base_sessions = step_sessions[0].len().max(1) as f64;
        let journey_funnel: Vec<serde_json::Value> = stage_names
            .iter()
            .enumerate()
            .map(|(i, (label, key))| {
                let s_cnt = step_sessions[i].len();
                let pct = ((s_cnt as f64 / base_sessions) * 1000.0).round() / 10.0;
                json!({
                    "key": key,
                    "stage": label,
                    "sessions": s_cnt,
                    "events": step_events[i],
                    "pct_of_visits": pct.min(100.0),
                })
            })
            .collect();

        let top_n = |map: BTreeMap<String, i64>, lim: usize| -> Vec<serde_json::Value> {
            let mut items: Vec<(String, i64)> = map.into_iter().collect();
            items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            items.truncate(lim);
            items
                .into_iter()
                .map(|(k, c)| json!({"label": k, "count": c}))
                .collect()
        };

        let breakdown: Vec<serde_json::Value> = event_counts
            .into_iter()
            .map(|(k, c)| json!({"event_type": k, "count": c}))
            .collect();

        Ok(json!({
            "kpis": {
                "total_events": total_events,
                "unique_sessions": all_sessions.len(),
                "purchases": step_events[4],
                "shipped": step_events[5],
                "delivered": step_events[6],
            },
            "journey_funnel": journey_funnel,
            "event_breakdown": breakdown,
            "top_filters": top_n(top_filters, 8),
            "top_sorts": top_n(top_sorts, 6),
            "top_searches": top_n(top_searches, 8),
            "recent_events": recent_stream,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    // ==================== USE-CASE-DRIVEN ADMIN APIS ====================

    /// Time-windowed business dashboard (`24h` | `7d` | `30d`) with period-over-period comparisons,
    /// daily/hourly revenue series, top selling categories & products, storefront funnel, and live
    /// online session activity from `product_events`.
    ///
    /// Windows and buckets align to natural boundaries in the caller's timezone (`tz_offset_min`,
    /// matching JS `Date.prototype.getTimezoneOffset()`, i.e. `UTC - local` in minutes):
    /// - `7d` / `30d`: whole calendar days from local midnight (`00:00`) through the end of today.
    /// - `24h`: whole clock hours (`:00`) through the end of the current hour.
    pub fn admin_dashboard(&self, window: &str, tz_offset_min: i32) -> Result<serde_json::Value> {
        let now = now_ms();
        let online_end = now + 1;
        const HOUR_MS: i64 = 3_600_000;
        const DAY_MS: i64 = 86_400_000;

        let (win_key, win_ms, bucket_ms, bucket_count) = match window {
            "24h" => ("24h", DAY_MS, HOUR_MS, 24usize),
            "7d" => ("7d", 7 * DAY_MS, DAY_MS, 7usize),
            _ => ("30d", 30 * DAY_MS, DAY_MS, 30usize),
        };
        let tz_offset_ms = i64::from(tz_offset_min.clamp(-840, 840)) * 60_000;
        let local_now = now - tz_offset_ms;
        let cur_end = (local_now.div_euclid(bucket_ms) + 1) * bucket_ms + tz_offset_ms;
        let cur_start = cur_end - win_ms;
        let prev_start = cur_start - win_ms;
        let online_cutoff = online_end - 300_000;

        // Pin one MVCC read snapshot across all parallel branches so KPIs, categories, products,
        // funnel, and operational counts reflect one consistent point in time.
        let snap_session = self.db.session();
        let snap_pin = snap_session.begin_read_only()?;
        let snap_ts = snap_pin.snapshot().read_ts;

        // Branch 1: Orders KPIs & bucket series aggregated in SQL (returns <= 2 * bucket_count rows).
        let ord_sql = format!(
            "SELECT bkt, \
                    COUNT(*) AS total_cnt, \
                    SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END) AS cancelled_cnt, \
                    SUM(CASE WHEN status != 'cancelled' THEN total_cents ELSE 0 END) AS rev_cents \
             FROM ( \
                 SELECT (created_at_ms - {prev_start}) / {bucket_ms} AS bkt, status, total_cents \
                 FROM orders \
                 WHERE created_at_ms >= {prev_start} AND created_at_ms < {cur_end} \
             ) o \
             GROUP BY bkt"
        );
        // Branch 2: Top selling categories in [cur_start, cur_end).
        let cat_sql = format!(
            "SELECT oi.category_id, SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS rev, COUNT(*) AS lines \
             FROM order_items oi \
             JOIN orders o ON o.id = oi.order_id \
             WHERE o.created_at_ms >= {cur_start} AND o.created_at_ms < {cur_end} AND o.status != 'cancelled' \
             GROUP BY oi.category_id"
        );
        // Branch 3: Top selling products in [cur_start, cur_end) + batched PK detail lookup.
        let prod_sql = format!(
            "SELECT oi.product_id, SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS rev \
             FROM order_items oi \
             JOIN orders o ON o.id = oi.order_id \
             WHERE o.created_at_ms >= {cur_start} AND o.created_at_ms < {cur_end} AND o.status != 'cancelled' \
             GROUP BY oi.product_id \
             ORDER BY rev DESC, units DESC \
             LIMIT 10"
        );
        // Branch 4: Live online users (last 5 minutes).
        let online_sql = format!(
            "SELECT session_id, user_id, page_path, created_at_ms \
             FROM product_events \
             WHERE created_at_ms >= {online_cutoff} AND created_at_ms < {online_end}"
        );
        // Branch 5: Storefront funnel sessions + stage event totals aggregated in SQL (<= 5 rows).
        let funnel_stage_case = "CASE event_type \
            WHEN 'page_view' THEN 0 \
            WHEN 'category_select' THEN 1 \
            WHEN 'filter_apply' THEN 1 \
            WHEN 'search' THEN 1 \
            WHEN 'sort_change' THEN 1 \
            WHEN 'product_view' THEN 2 \
            WHEN 'add_to_cart' THEN 3 \
            WHEN 'purchase' THEN 4 \
            ELSE -1 END";
        // Fulfillment `order_*` events carry non-funnel `event_type`s (mapped to `-1` and dropped
        // by `max_stage >= 0`) and `user_id = 0`, while `track_product_event` normalizes empty
        // `session_id`s to `"anon"`. Filtering `session_id NOT LIKE 'order_%'` here was redundant
        // and forced `funnel_user_sql` to read and decompress the unused `session_id` column.
        let funnel_sess_sql = format!(
            "SELECT max_stage, \
                    COUNT(*) AS sessions, \
                    SUM(e0) AS e0, SUM(e1) AS e1, SUM(e2) AS e2, SUM(e3) AS e3, SUM(e4) AS e4 \
             FROM ( \
                 SELECT session_id, \
                        MAX({funnel_stage_case}) AS max_stage, \
                        SUM(CASE WHEN event_type = 'page_view' THEN 1 ELSE 0 END) AS e0, \
                        SUM(CASE WHEN event_type IN ('category_select', 'filter_apply', 'search', 'sort_change') THEN 1 ELSE 0 END) AS e1, \
                        SUM(CASE WHEN event_type = 'product_view' THEN 1 ELSE 0 END) AS e2, \
                        SUM(CASE WHEN event_type = 'add_to_cart' THEN 1 ELSE 0 END) AS e3, \
                        SUM(CASE WHEN event_type = 'purchase' THEN 1 ELSE 0 END) AS e4 \
                 FROM product_events \
                 WHERE created_at_ms >= {cur_start} AND created_at_ms < {cur_end} \
                 GROUP BY session_id \
             ) s \
             WHERE max_stage >= 0 \
             GROUP BY max_stage"
        );
        // Branch 6: Storefront funnel customers aggregated in SQL (<= 5 rows).
        let funnel_user_sql = format!(
            "SELECT max_stage, COUNT(*) AS customers \
             FROM ( \
                 SELECT user_id, MAX({funnel_stage_case}) AS max_stage \
                 FROM product_events \
                 WHERE created_at_ms >= {cur_start} AND created_at_ms < {cur_end} \
                   AND user_id > 0 \
                 GROUP BY user_id \
             ) u \
             WHERE max_stage >= 0 \
             GROUP BY max_stage"
        );
        let pending_sql =
            "SELECT COUNT(*) AS cnt FROM orders WHERE status = 'paid' OR status = 'packed'";

        struct TopProdAgg {
            id: i64,
            units: i64,
            rev: i64,
        }

        let run_ord = || {
            let mut t = Vec::new();
            let rs = self.timed_query_at_local(snap_ts, &ord_sql, &mut t);
            (rs, t)
        };
        let run_cat = || {
            let mut t = Vec::new();
            let rs = self.timed_query_at_local(snap_ts, &cat_sql, &mut t);
            (rs, t)
        };
        let run_prod = || {
            let mut t = Vec::new();
            let out = (|| -> Result<(Vec<TopProdAgg>, Option<rizzdb::QueryRows>)> {
                let prod_rs = self.timed_query_at_local(snap_ts, &prod_sql, &mut t)?;
                let mut prod_agg = Vec::with_capacity(prod_rs.len());
                for row in prod_rs.iter() {
                    prod_agg.push(TopProdAgg {
                        id: row.get_i64("product_id")?.unwrap_or(0),
                        units: row.get_i64("units")?.unwrap_or(0),
                        rev: row.get_i64("rev")?.unwrap_or(0),
                    });
                }
                if prod_agg.is_empty() {
                    return Ok((prod_agg, None));
                }
                let ids: Vec<String> = prod_agg.iter().map(|p| p.id.to_string()).collect();
                let pinfo_sql = format!(
                    "SELECT id, sku, name, category_id, brand, price_cents, stock \
                     FROM products WHERE id IN ({})",
                    ids.join(", ")
                );
                let pinfo_rs = self.timed_query_at_local(snap_ts, &pinfo_sql, &mut t)?;
                Ok((prod_agg, Some(pinfo_rs)))
            })();
            (out, t)
        };
        let run_online = || {
            let mut t = Vec::new();
            let rs = self.timed_query_at_local(snap_ts, &online_sql, &mut t);
            (rs, t)
        };
        let run_fsess = || {
            let mut t = Vec::new();
            let rs = self.timed_query_at_local(snap_ts, &funnel_sess_sql, &mut t);
            (rs, t)
        };
        let run_fuser = || {
            let mut t = Vec::new();
            let rs = self.timed_query_at_local(snap_ts, &funnel_user_sql, &mut t);
            (rs, t)
        };
        let run_alerts = || {
            let mut t = Vec::new();
            let out = (|| -> Result<(i64, i64)> {
                let pending_rs = self.timed_query_at_local(snap_ts, pending_sql, &mut t)?;
                let pending_fulfillment = pending_rs
                    .iter()
                    .next()
                    .and_then(|r| r.get_i64("cnt").ok().flatten())
                    .unwrap_or(0);
                // Banded bitmap (`idx_products_stock_bands` with `BANDS (1, 11)`):
                // `stock < 11` aligns exactly on band bound 11 (zero edge-band row fetches).
                let fq = FacetQuery::table("products")
                    .filter(rizzdb::col("stock").lt(rizzdb::lit(Value::Int64(11))));
                let t0 = Instant::now();
                let (res, profile) = rizzdb::profile::capture(|| self.db.facets_at(snap_ts, &fq));
                let ms = t0.elapsed().as_secs_f64() * 1_000.0;
                let start_unix_ns = crate::otel::unix_ns_at(t0);
                let (fc, path) = match res {
                    Ok(ok) => ok,
                    Err(e) => {
                        t.push(QueryTrace {
                            sql: "FACETS products WHERE stock < 11 (low_stock)".to_owned(),
                            ms,
                            start_unix_ns,
                            profile: Some(profile),
                            plan: Some(format!("ERROR: {e}")),
                            ..Default::default()
                        });
                        return Err(e);
                    }
                };
                t.push(QueryTrace {
                    sql: format!("FACETS products [{path:?}] WHERE stock < 11 (low_stock)"),
                    ms,
                    start_unix_ns,
                    profile: Some(profile),
                    rows: 1,
                    plan: Some(format!("FacetPath::{path:?}")),
                    rows_fetched: Some(fc.rows_fetched),
                    ..Default::default()
                });
                Ok((pending_fulfillment, fc.matched as i64))
            })();
            (out, t)
        };

        // Bound concurrency by hardware CPU quota so we never oversubscribe CPU-bound scans:
        // - 1 vCPU (e.g. Cloud Run `--cpu=1`): sequential over the pinned snapshot.
        // - 2 vCPUs: 2 balanced workers (`ord`+`cat`+`prod`+`online`+`alerts` vs `fsess`+`fuser`).
        // - >=3 vCPUs: 3 balanced workers (`ord`+`cat`+`online`+`alerts`, `prod` starting at t=0
        //   so `order_items` is warm before `cat` and `products IN (...)` starts immediately, and
        //   `fsess`+`fuser` warming `product_events` sequentially).
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(3);
        let (ord_res, cat_res, prod_res, online_res, fsess_res, fuser_res, alerts_res) =
            match workers {
                3.. => std::thread::scope(|s| {
                    let h_ord_cat = s.spawn(|| (run_ord(), run_cat(), run_online(), run_alerts()));
                    let h_prod = s.spawn(run_prod);
                    let h_funnel = s.spawn(|| (run_fsess(), run_fuser()));
                    let (ord_r, cat_r, online_r, alerts_r) =
                        h_ord_cat.join().expect("dashboard orders/cat thread");
                    let prod_r = h_prod.join().expect("dashboard top products thread");
                    let (fsess_r, fuser_r) = h_funnel.join().expect("dashboard funnel thread");
                    (ord_r, cat_r, prod_r, online_r, fsess_r, fuser_r, alerts_r)
                }),
                2 => std::thread::scope(|s| {
                    let h_sales =
                        s.spawn(|| (run_ord(), run_cat(), run_prod(), run_online(), run_alerts()));
                    let h_funnel = s.spawn(|| (run_fsess(), run_fuser()));
                    let (ord_r, cat_r, prod_r, online_r, alerts_r) =
                        h_sales.join().expect("dashboard sales thread");
                    let (fsess_r, fuser_r) = h_funnel.join().expect("dashboard funnel thread");
                    (ord_r, cat_r, prod_r, online_r, fsess_r, fuser_r, alerts_r)
                }),
                _ => (
                    run_ord(),
                    run_cat(),
                    run_prod(),
                    run_online(),
                    run_fsess(),
                    run_fuser(),
                    run_alerts(),
                ),
            };
        drop(snap_pin);

        // Flush all branch traces onto the request thread's OTel context in deterministic order.
        let mut traces = Vec::new();
        for branch_traces in [
            ord_res.1,
            cat_res.1,
            prod_res.1,
            online_res.1,
            fsess_res.1,
            fuser_res.1,
            alerts_res.1,
        ] {
            for tr in branch_traces {
                crate::otel::push_request_trace(tr.to_json());
                traces.push(tr);
            }
        }

        let ord_rs = ord_res.0?;
        let cat_rs = cat_res.0?;
        let (prod_agg, pinfo_rs_opt) = prod_res.0?;
        let online_rs = online_res.0?;
        let fsess_rs = fsess_res.0?;
        let fuser_rs = fuser_res.0?;
        let (pending_fulfillment, low_stock_count) = alerts_res.0?;

        // 1. Assemble orders KPIs & bucket series from SQL-aggregated buckets.
        let mut cur_rev_cents = 0i64;
        let mut prev_rev_cents = 0i64;
        let mut cur_orders = 0i64;
        let mut prev_orders = 0i64;
        let mut cur_cancelled = 0i64;
        let mut cur_buckets_rev = vec![0i64; bucket_count];
        let mut prev_buckets_rev = vec![0i64; bucket_count];
        let mut cur_buckets_ord = vec![0i64; bucket_count];

        for row in ord_rs.iter() {
            let bkt = row.get_i64("bkt")?.unwrap_or(-1);
            let total_cnt = row.get_i64("total_cnt")?.unwrap_or(0);
            let cancelled_cnt = row.get_i64("cancelled_cnt")?.unwrap_or(0);
            let rev_cents = row.get_i64("rev_cents")?.unwrap_or(0);
            let active_cnt = total_cnt - cancelled_cnt;
            if bkt >= 0 && (bkt as usize) < bucket_count {
                let idx = bkt as usize;
                prev_rev_cents += rev_cents;
                prev_orders += active_cnt;
                prev_buckets_rev[idx] += rev_cents;
            } else if bkt >= bucket_count as i64 && (bkt as usize) < bucket_count * 2 {
                let idx = (bkt as usize) - bucket_count;
                cur_cancelled += cancelled_cnt;
                cur_rev_cents += rev_cents;
                cur_orders += active_cnt;
                cur_buckets_rev[idx] += rev_cents;
                cur_buckets_ord[idx] += active_cnt;
            }
        }

        let cur_aov = if cur_orders > 0 {
            cur_rev_cents / cur_orders
        } else {
            0
        };
        let prev_aov = if prev_orders > 0 {
            prev_rev_cents / prev_orders
        } else {
            0
        };
        let pct_delta = |cur: i64, prev: i64| -> Option<f64> {
            if prev <= 0 {
                None
            } else {
                Some((((cur - prev) as f64 / prev as f64) * 1000.0).round() / 10.0)
            }
        };

        let series: Vec<serde_json::Value> = (0..bucket_count)
            .map(|i| {
                let bucket_ts = cur_start + (i as i64) * bucket_ms;
                json!({
                    "ts_ms": bucket_ts,
                    "revenue_cents": cur_buckets_rev[i],
                    "prev_revenue_cents": prev_buckets_rev[i],
                    "orders": cur_buckets_ord[i],
                })
            })
            .collect();

        // 2. Top selling categories.
        let mut cat_rows: Vec<(i64, i64, i64, i64)> = Vec::new();
        for row in cat_rs.iter() {
            let cid = row.get_i64("category_id")?.unwrap_or(0);
            let units = row.get_i64("units")?.unwrap_or(0);
            let rev = row.get_i64("rev")?.unwrap_or(0);
            let lines = row.get_i64("lines")?.unwrap_or(0);
            cat_rows.push((cid, units, rev, lines));
        }
        cat_rows.sort_by_key(|a| std::cmp::Reverse(a.2));
        let cat_rev_sum: i64 = cat_rows.iter().map(|r| r.2).sum::<i64>().max(1);
        let top_categories: Vec<serde_json::Value> = cat_rows
            .into_iter()
            .map(|(cid, units, rev, lines)| {
                let name = CATEGORIES
                    .iter()
                    .find(|c| c.0 == cid)
                    .map_or("Other", |c| c.2);
                json!({
                    "category_id": cid,
                    "name": name,
                    "units": units,
                    "revenue_cents": rev,
                    "lines": lines,
                    "share_pct": ((rev as f64 / cat_rev_sum as f64) * 1000.0).round() / 10.0,
                })
            })
            .collect();

        // 3. Top selling products.
        let mut top_products = Vec::new();
        if let Some(pinfo_rs) = pinfo_rs_opt {
            let mut pmap: BTreeMap<i64, (String, String, i64, String, i64, i64)> = BTreeMap::new();
            for row in pinfo_rs.iter() {
                let id = row.get_i64("id")?.unwrap_or(0);
                pmap.insert(
                    id,
                    (
                        row.get_str("sku")?.unwrap_or("").to_owned(),
                        row.get_str("name")?.unwrap_or("").to_owned(),
                        row.get_i64("category_id")?.unwrap_or(0),
                        row.get_str("brand")?.unwrap_or("").to_owned(),
                        row.get_i64("price_cents")?.unwrap_or(0),
                        row.get_i64("stock")?.unwrap_or(0),
                    ),
                );
            }
            for TopProdAgg {
                id: pid,
                units,
                rev,
            } in prod_agg
            {
                if let Some((sku, name, cid, brand, price_cents, stock)) = pmap.get(&pid) {
                    let cat_name = CATEGORIES
                        .iter()
                        .find(|c| c.0 == *cid)
                        .map_or("Other", |c| c.2);
                    top_products.push(json!({
                        "id": pid,
                        "sku": sku,
                        "name": name,
                        "category_id": cid,
                        "category_name": cat_name,
                        "brand": brand,
                        "price_cents": price_cents,
                        "stock": stock,
                        "units_sold": units,
                        "revenue_cents": rev,
                    }));
                }
            }
        }

        // 4. Live online users (last 5 minutes) + SQL-aggregated storefront funnel.
        let mut online_session_latest: BTreeMap<String, (i64, String)> = BTreeMap::new();
        let mut online_users: BTreeSet<i64> = BTreeSet::new();
        let mut events_5m = 0i64;
        for row in online_rs.iter() {
            events_5m += 1;
            let sess = row.get_str("session_id")?.unwrap_or("");
            if !is_storefront_session(sess) {
                continue;
            }
            let uid = row.get_i64("user_id")?.unwrap_or(0);
            let path = row.get_str("page_path")?.unwrap_or("/");
            let ts = row.get_i64("created_at_ms")?.unwrap_or(0);
            online_session_latest
                .entry(sess.to_owned())
                .and_modify(|cur| {
                    if ts >= cur.0 {
                        *cur = (ts, path.to_owned());
                    }
                })
                .or_insert_with(|| (ts, path.to_owned()));
            if uid > 0 {
                online_users.insert(uid);
            }
        }

        let mut step_session_counts = [0usize; 5];
        let mut step_events = [0i64; 5];
        for row in fsess_rs.iter() {
            let max_st = row.get_i64("max_stage")?.unwrap_or(-1);
            let cnt = usize::try_from(row.get_i64("sessions")?.unwrap_or(0)).unwrap_or(0);
            if (0..5).contains(&max_st) {
                for c in &mut step_session_counts[..=max_st as usize] {
                    *c += cnt;
                }
            }
            step_events[0] += row.get_i64("e0")?.unwrap_or(0);
            step_events[1] += row.get_i64("e1")?.unwrap_or(0);
            step_events[2] += row.get_i64("e2")?.unwrap_or(0);
            step_events[3] += row.get_i64("e3")?.unwrap_or(0);
            step_events[4] += row.get_i64("e4")?.unwrap_or(0);
        }

        let mut step_user_counts = [0usize; 5];
        for row in fuser_rs.iter() {
            let max_st = row.get_i64("max_stage")?.unwrap_or(-1);
            let cnt = usize::try_from(row.get_i64("customers")?.unwrap_or(0)).unwrap_or(0);
            if (0..5).contains(&max_st) {
                for c in &mut step_user_counts[..=max_st as usize] {
                    *c += cnt;
                }
            }
        }

        let mut active_pages: BTreeMap<String, i64> = BTreeMap::new();
        for (_, path) in online_session_latest.values() {
            *active_pages.entry(path.clone()).or_insert(0) += 1;
        }

        let base_u = step_user_counts[0].max(1) as f64;
        let conversion_pct = ((step_user_counts[4] as f64 / base_u) * 1000.0).round() / 10.0;
        let funnel_labels = [
            ("Page View", "page_view"),
            ("Explore (Search / Filter)", "explore"),
            ("Product View", "product_view"),
            ("Add to Cart", "add_to_cart"),
            ("Purchase", "purchase"),
        ];
        let funnel: Vec<serde_json::Value> = funnel_labels
            .iter()
            .enumerate()
            .map(|(i, (label, key))| {
                let uc = step_user_counts[i];
                let sc = step_session_counts[i];
                json!({
                    "key": key,
                    "stage": label,
                    "customers": uc,
                    "sessions": sc,
                    "events": step_events[i],
                    "pct": (((uc as f64 / base_u) * 1000.0).round() / 10.0).min(100.0),
                })
            })
            .collect();

        let mut pages_vec: Vec<(String, i64)> = active_pages.into_iter().collect();
        pages_vec.sort_by_key(|a| std::cmp::Reverse(a.1));
        pages_vec.truncate(5);

        Ok(json!({
            "window": win_key,
            "window_start_ms": cur_start,
            "window_end_ms": cur_end,
            "online_cutoff_ms": online_cutoff,
            "online_end_ms": online_end,
            "bucket_ms": bucket_ms,
            "kpis": {
                "revenue_cents": cur_rev_cents,
                "prev_revenue_cents": prev_rev_cents,
                "revenue_delta_pct": pct_delta(cur_rev_cents, prev_rev_cents),
                "orders": cur_orders,
                "prev_orders": prev_orders,
                "orders_delta_pct": pct_delta(cur_orders, prev_orders),
                "cancelled_orders": cur_cancelled,
                "aov_cents": cur_aov,
                "prev_aov_cents": prev_aov,
                "aov_delta_pct": pct_delta(cur_aov, prev_aov),
                "online_sessions": online_session_latest.len(),
                "online_users": online_users.len(),
                "events_5m": events_5m,
                "conversion_pct": conversion_pct,
                "tracked_customers": step_user_counts[0],
                "tracked_sessions": step_session_counts[0],
                "pending_fulfillment": pending_fulfillment,
                "low_stock_count": low_stock_count,
            },
            "series": series,
            "top_categories": top_categories,
            "top_products": top_products,
            "funnel": funnel,
            "active_pages": pages_vec.into_iter().map(|(p, c)| json!({"path": p, "sessions": c})).collect::<Vec<_>>(),
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Searches and paginates catalog products for Admin Catalog & Inventory management
    /// using keyset cursor pagination (no `OFFSET`).
    /// Uses the lazy disk-backed FTS index (`idx_products_fts`) when a query string is provided.
    pub fn admin_list_products(
        &self,
        q: Option<&str>,
        category_id: Option<i64>,
        stock_filter: Option<&str>,
        after: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);

        let cat_name_of = |cid: i64| -> &'static str {
            crate::seed::CATEGORIES
                .iter()
                .find(|c| c.0 == cid)
                .map_or("Other", |c| c.2)
        };
        let color_hex_of = |col: &str| -> &'static str {
            crate::facets::COLORS
                .iter()
                .find(|c| c.name == col)
                .map_or("#334155", |c| c.hex)
        };

        let raw_q = q.map(str::trim).unwrap_or("");
        if !raw_q.is_empty() {
            // Fast path: #123 or plain numeric product ID.
            let stripped = raw_q.strip_prefix('#').unwrap_or(raw_q);
            let mut matched_ids: Vec<i64> = Vec::new();
            if let Ok(pid) = stripped.parse::<i64>() {
                matched_ids.push(pid);
            } else {
                let t0 = Instant::now();
                let hits = self.db.fts_search("idx_products_fts", raw_q, 500)?;
                traces.push(QueryTrace {
                    sql: format!("FTS idx_products_fts '{raw_q}' LIMIT 500"),
                    ms: t0.elapsed().as_secs_f64() * 1_000.0,
                    start_unix_ns: crate::otel::unix_ns_at(t0),
                    rows: hits.rows.len(),
                    ..Default::default()
                });
                for row in hits.rows.iter() {
                    if let Some(pid) = row.get_i64("id")? {
                        matched_ids.push(pid);
                    }
                }
            }

            if matched_ids.is_empty() {
                return Ok(json!({
                    "limit": lim,
                    "total": 0,
                    "has_more": false,
                    "has_prev": false,
                    "next_cursor": serde_json::Value::Null,
                    "prev_cursor": serde_json::Value::Null,
                    "products": [],
                    "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
                }));
            }

            let in_list: Vec<String> = matched_ids.iter().map(ToString::to_string).collect();
            let mut conds = vec![format!("id IN ({})", in_list.join(", "))];
            if let Some(cid) = category_id {
                conds.push(format!("category_id = {cid}"));
            }
            match stock_filter {
                Some("low") => conds.push("stock <= 10".to_owned()),
                Some("out") => conds.push("stock = 0".to_owned()),
                _ => {}
            }
            let sql = format!(
                "SELECT id, sku, name, category_id, brand, color, warranty_months, price_cents, stock, in_stock, rating_tenths \
                 FROM products WHERE {}",
                conds.join(" AND ")
            );
            let rs = self.timed_query(&sql, &mut traces)?;
            let mut by_id: BTreeMap<i64, serde_json::Value> = BTreeMap::new();
            for row in rs.iter() {
                let id = row.get_i64("id")?.unwrap_or(0);
                let cid = row.get_i64("category_id")?.unwrap_or(0);
                let col = row.get_str("color")?.unwrap_or("Obsidian Black");
                by_id.insert(
                    id,
                    json!({
                        "id": id,
                        "sku": row.get_str("sku")?,
                        "name": row.get_str("name")?,
                        "category_id": cid,
                        "category_name": cat_name_of(cid),
                        "brand": row.get_str("brand")?,
                        "color": col,
                        "color_hex": color_hex_of(col),
                        "warranty_months": row.get_i64("warranty_months")?,
                        "price_cents": row.get_i64("price_cents")?,
                        "stock": row.get_i64("stock")?,
                        "in_stock": row.get_bool("in_stock")?.unwrap_or(false),
                        "rating_tenths": row.get_i64("rating_tenths")?,
                    }),
                );
            }
            // Preserve FTS relevance order with bounded rank cursor (`r_{idx}`).
            let ordered: Vec<serde_json::Value> = matched_ids
                .into_iter()
                .filter_map(|id| by_id.remove(&id))
                .collect();
            let total = ordered.len();
            let (start, end) = match parse_rank_cursor(after, before) {
                CursorMode::First => (0, lim.min(total)),
                CursorMode::After(idx) => {
                    let s = idx.saturating_add(1).min(total);
                    (s, (s + lim).min(total))
                }
                CursorMode::Before(idx) => {
                    let e = idx.min(total);
                    (e.saturating_sub(lim), e)
                }
            };
            let has_prev = start > 0 && start < end;
            let has_more = end < total && start < end;
            let next_cursor = if has_more {
                Some(format!("r_{}", end - 1))
            } else {
                None
            };
            let prev_cursor = if has_prev {
                Some(format!("r_{start}"))
            } else {
                None
            };
            let slice: Vec<serde_json::Value> = ordered
                .into_iter()
                .skip(start)
                .take(end.saturating_sub(start))
                .collect();
            return Ok(json!({
                "limit": lim,
                "total": total,
                "has_more": has_more,
                "has_prev": has_prev,
                "next_cursor": next_cursor,
                "prev_cursor": prev_cursor,
                "products": slice,
                "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
            }));
        }

        // Unfiltered / category / stock filter SQL path (keyset-paginated).
        let mut conds = Vec::new();
        if let Some(cid) = category_id {
            conds.push(format!("category_id = {cid}"));
        }
        let sort_by_stock = matches!(stock_filter, Some("low" | "out"));
        match stock_filter {
            Some("low") => conds.push("stock <= 10".to_owned()),
            Some("out") => conds.push("stock = 0".to_owned()),
            _ => {}
        }
        let where_clause = join_where(&conds);
        let cnt_rs = self.timed_query(
            &format!("SELECT COUNT(*) AS cnt FROM products{where_clause}"),
            &mut traces,
        )?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;

        let mut page_conds = conds;
        let (order_clause, is_after, is_before) = if sort_by_stock {
            let c = parse_stock_id_cursor(after, before);
            let ord = match c {
                CursorMode::First => "ORDER BY stock ASC, id ASC",
                CursorMode::After((st, id)) => {
                    page_conds.push(format!("(stock > {st} OR (stock = {st} AND id > {id}))"));
                    "ORDER BY stock ASC, id ASC"
                }
                CursorMode::Before((st, id)) => {
                    page_conds.push(format!("(stock < {st} OR (stock = {st} AND id < {id}))"));
                    "ORDER BY stock DESC, id DESC"
                }
            };
            (ord, c.is_after(), c.is_before())
        } else {
            let c = parse_i64_cursor(after, before);
            let ord = match c {
                CursorMode::First => "ORDER BY id ASC",
                CursorMode::After(id) => {
                    page_conds.push(format!("id > {id}"));
                    "ORDER BY id ASC"
                }
                CursorMode::Before(id) => {
                    page_conds.push(format!("id < {id}"));
                    "ORDER BY id DESC"
                }
            };
            (ord, c.is_after(), c.is_before())
        };
        let page_where = join_where(&page_conds);
        let fetch_lim = lim + 1;
        let sql = format!(
            "SELECT id, sku, name, category_id, brand, color, warranty_months, price_cents, stock, in_stock, rating_tenths \
             FROM products{page_where} {order_clause} LIMIT {fetch_lim}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let (row_indices, has_more, has_prev) =
            cursor_row_order(rs.len(), lim, total, is_after, is_before);
        let mut products = Vec::with_capacity(row_indices.len());
        let mut first_key: Option<(i64, i64)> = None;
        let mut last_key: Option<(i64, i64)> = None;
        for &idx in &row_indices {
            let row = rs.row(idx);
            let id = row.get_i64("id")?.unwrap_or(0);
            let stock = row.get_i64("stock")?.unwrap_or(0);
            if first_key.is_none() {
                first_key = Some((stock, id));
            }
            last_key = Some((stock, id));
            let cid = row.get_i64("category_id")?.unwrap_or(0);
            let col = row.get_str("color")?.unwrap_or("Obsidian Black");
            products.push(json!({
                "id": id,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "category_id": cid,
                "category_name": cat_name_of(cid),
                "brand": row.get_str("brand")?,
                "color": col,
                "color_hex": color_hex_of(col),
                "warranty_months": row.get_i64("warranty_months")?,
                "price_cents": row.get_i64("price_cents")?,
                "stock": stock,
                "in_stock": row.get_bool("in_stock")?.unwrap_or(false),
                "rating_tenths": row.get_i64("rating_tenths")?,
            }));
        }
        let fmt_key = |(st, id): (i64, i64)| {
            if sort_by_stock {
                format!("{st}_{id}")
            } else {
                id.to_string()
            }
        };
        let next_cursor = if has_more {
            last_key.map(fmt_key)
        } else {
            None
        };
        let prev_cursor = if has_prev {
            first_key.map(fmt_key)
        } else {
            None
        };

        Ok(json!({
            "limit": lim,
            "total": total,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
            "products": products,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Returns a complete Admin product view: all editable fields (including specs JSON),
    /// 7d/30d sales performance, recent ACID inventory movements, and all product reviews.
    pub fn admin_get_product(&self, product_id: i64) -> Result<Option<serde_json::Value>> {
        let mut traces = Vec::new();
        let rs = self.timed_query(
            &format!(
                "SELECT id, sku, name, category_id, brand, color, warranty_months, price_cents, stock, in_stock, rating_tenths, tags, specs \
                 FROM products WHERE id = {product_id}"
            ),
            &mut traces,
        )?;
        let Some(row) = rs.iter().next() else {
            return Ok(None);
        };
        let cid = row.get_i64("category_id")?.unwrap_or(0);
        let col = row.get_str("color")?.unwrap_or("Obsidian Black");
        let cat_name = CATEGORIES
            .iter()
            .find(|c| c.0 == cid)
            .map_or("Other", |c| c.2);
        let color_hex = crate::facets::COLORS
            .iter()
            .find(|c| c.name == col)
            .map_or("#334155", |c| c.hex);
        let specs_raw = row.get_json("specs")?.unwrap_or("{}");
        let specs_val: serde_json::Value = serde_json::from_str(specs_raw)
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));

        let product_json = json!({
            "id": product_id,
            "sku": row.get_str("sku")?,
            "name": row.get_str("name")?,
            "category_id": cid,
            "category_name": cat_name,
            "brand": row.get_str("brand")?,
            "color": col,
            "color_hex": color_hex,
            "warranty_months": row.get_i64("warranty_months")?,
            "price_cents": row.get_i64("price_cents")?,
            "stock": row.get_i64("stock")?,
            "in_stock": row.get_bool("in_stock")?.unwrap_or(false),
            "rating_tenths": row.get_i64("rating_tenths")?,
            "tags": row.get_str("tags")?,
            "specs": specs_val,
        });

        // 7d & 30d sales for this product via idx_items_product + orders PK join.
        let now = now_ms();
        let cut_7d = now - 7 * 86_400_000;
        let cut_30d = now - 30 * 86_400_000;
        let sales_rs = self.timed_query(
            &format!(
                "SELECT oi.qty, oi.line_total_cents, o.status, o.created_at_ms \
                 FROM order_items oi \
                 JOIN orders o ON o.id = oi.order_id \
                 WHERE oi.product_id = {product_id}"
            ),
            &mut traces,
        )?;
        let (mut units_7d, mut rev_7d, mut units_30d, mut rev_30d, mut units_all, mut rev_all) =
            (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
        for sr in sales_rs.iter() {
            if sr.get_str("status")?.unwrap_or("") == "cancelled" {
                continue;
            }
            let qty = sr.get_i64("qty")?.unwrap_or(0);
            let rev = sr.get_i64("line_total_cents")?.unwrap_or(0);
            let ts = sr.get_i64("created_at_ms")?.unwrap_or(0);
            units_all += qty;
            rev_all += rev;
            if ts >= cut_30d {
                units_30d += qty;
                rev_30d += rev;
            }
            if ts >= cut_7d {
                units_7d += qty;
                rev_7d += rev;
            }
        }

        // Recent inventory movements for this product.
        let mov_rs = self.timed_query(
            &format!(
                "SELECT id, warehouse_id, delta_qty, reason, ref_order_id, created_at_ms \
                 FROM inventory_movements \
                 WHERE product_id = {product_id} \
                 ORDER BY id DESC LIMIT 15"
            ),
            &mut traces,
        )?;
        let mut movements = Vec::with_capacity(mov_rs.len());
        for mr in mov_rs.iter() {
            let wid = mr.get_i64("warehouse_id")?.unwrap_or(1);
            let wcode = WAREHOUSES
                .iter()
                .find(|w| w.0 == wid)
                .map_or("PRG-1", |w| w.1);
            movements.push(json!({
                "id": mr.get_i64("id")?,
                "warehouse_id": wid,
                "warehouse_code": wcode,
                "delta_qty": mr.get_i64("delta_qty")?,
                "reason": mr.get_str("reason")?,
                "ref_order_id": mr.get_i64("ref_order_id")?,
                "created_at_ms": mr.get_i64("created_at_ms")?,
            }));
        }

        // Reviews for this product (all moderation states).
        let rev_rs = self.timed_query(
            &format!(
                "SELECT r.id, r.user_id, r.rating, r.title, r.body, r.verified_purchase, r.status, r.created_at_ms, u.name AS user_name \
                 FROM reviews r \
                 JOIN users u ON u.id = r.user_id \
                 WHERE r.product_id = {product_id} \
                 ORDER BY r.id DESC LIMIT 30"
            ),
            &mut traces,
        )?;
        let mut reviews = Vec::with_capacity(rev_rs.len());
        for rr in rev_rs.iter() {
            reviews.push(json!({
                "id": rr.get_i64("id")?,
                "user_id": rr.get_i64("user_id")?,
                "user_name": rr.get_str("user_name")?,
                "rating": rr.get_i64("rating")?,
                "title": rr.get_str("title")?,
                "body": rr.get_str("body")?,
                "verified_purchase": rr.get_bool("verified_purchase")?.unwrap_or(false),
                "status": rr.get_str("status")?,
                "created_at_ms": rr.get_i64("created_at_ms")?,
            }));
        }

        Ok(Some(json!({
            "product": product_json,
            "sales": {
                "units_7d": units_7d,
                "revenue_7d_cents": rev_7d,
                "units_30d": units_30d,
                "revenue_30d_cents": rev_30d,
                "units_all": units_all,
                "revenue_all_cents": rev_all,
            },
            "movements": movements,
            "reviews": reviews,
            "warehouses": WAREHOUSES.iter().map(|&(id, code, name, city, country)| json!({
                "id": id, "code": code, "name": name, "city": city, "country": country
            })).collect::<Vec<_>>(),
            "colors": crate::facets::COLORS.iter().map(|c| json!({
                "name": c.name, "hex": c.hex
            })).collect::<Vec<_>>(),
            "brands": BRANDS,
            "warranties": crate::facets::WARRANTIES,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    /// Updates a product's editable catalog fields (SKU, name, category, brand, price, warranty,
    /// color, tags, specs JSON) and optionally applies an ACID stock adjustment recorded in
    /// `inventory_movements` in one transaction.
    pub fn admin_update_product(
        &self,
        product_id: i64,
        patch: &AdminProductUpdate<'_>,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let mut traces = Vec::new();
        let t_tx = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;

        let cur_rs = conn.query(&format!(
            "SELECT sku, name, category_id, brand, price_cents, warranty_months, color, stock, tags, specs \
             FROM products WHERE id = {product_id}"
        ))?;
        let Some(cur) = cur_rs.iter().next() else {
            conn.rollback()?;
            return Ok(Err(format!("product #{product_id} not found")));
        };
        let cur_sku = cur.get_str("sku")?.unwrap_or("").to_owned();
        let cur_name = cur.get_str("name")?.unwrap_or("").to_owned();
        let cur_cat = cur.get_i64("category_id")?.unwrap_or(1);
        let cur_brand = cur.get_str("brand")?.unwrap_or("NordTech").to_owned();
        let cur_price = cur.get_i64("price_cents")?.unwrap_or(0);
        let cur_warranty = cur.get_i64("warranty_months")?.unwrap_or(24);
        let cur_color = cur.get_str("color")?.unwrap_or("Obsidian Black").to_owned();
        let cur_stock = cur.get_i64("stock")?.unwrap_or(0);
        let cur_tags = cur.get_str("tags")?.unwrap_or("").to_owned();
        let cur_specs_raw = cur.get_json("specs")?.unwrap_or("{}").to_owned();

        let next_sku = match patch.sku.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("SKU cannot be empty".to_owned()));
            }
            None => cur_sku,
        };
        let next_name = match patch.name.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("product name cannot be empty".to_owned()));
            }
            None => cur_name,
        };
        let next_cat = match patch.category_id {
            Some(cid) if CATEGORIES.iter().any(|c| c.0 == cid) => cid,
            Some(cid) => {
                conn.rollback()?;
                return Ok(Err(format!("invalid category_id {cid}")));
            }
            None => cur_cat,
        };
        let next_brand = match patch.brand.map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("brand cannot be empty".to_owned()));
            }
            None => cur_brand,
        };
        let next_price = match patch.price_cents {
            Some(p) if p > 0 => p,
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("price must be greater than $0".to_owned()));
            }
            None => cur_price,
        };
        let next_warranty = match patch.warranty_months {
            Some(w) if (0..=120).contains(&w) => w,
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("warranty must be 0..=120 months".to_owned()));
            }
            None => cur_warranty,
        };
        let next_color = patch
            .color
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(cur_color, ToOwned::to_owned);
        let next_tags = patch
            .tags
            .map(str::trim)
            .map_or(cur_tags, ToOwned::to_owned);
        let next_specs_val: serde_json::Value = match patch.specs {
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                conn.rollback()?;
                return Ok(Err("specs must be a JSON object".to_owned()));
            }
            None => serde_json::from_str(&cur_specs_raw)
                .unwrap_or_else(|_| serde_json::Value::Object(Default::default())),
        };
        let next_specs_json = rizzdb::Json::from_value(&next_specs_val);

        let delta = patch.stock_delta.unwrap_or(0);
        let next_stock = cur_stock + delta;
        if next_stock < 0 {
            conn.rollback()?;
            return Ok(Err(format!(
                "stock cannot go negative (current {cur_stock}, delta {delta})"
            )));
        }

        let upd = self.db.prepare(
            "UPDATE products SET sku = $1, name = $2, category_id = $3, brand = $4, price_cents = $5, warranty_months = $6, color = $7, stock = $8, in_stock = $9, tags = $10, specs = $11 WHERE id = $12",
        )?;
        conn.execute_prepared(
            &upd,
            &[
                Value::text(&next_sku),
                Value::text(&next_name),
                Value::Int64(next_cat),
                Value::text(&next_brand),
                Value::Int64(next_price),
                Value::Int64(next_warranty),
                Value::text(&next_color),
                Value::Int64(next_stock),
                Value::Bool(next_stock > 0),
                Value::text(&next_tags),
                Value::Json(next_specs_json),
                Value::Int64(product_id),
            ],
        )?;

        if delta != 0 {
            let mov_id = self.next_movement_id.fetch_add(1, Ordering::Relaxed);
            let wh_id = if WAREHOUSES.iter().any(|w| w.0 == patch.warehouse_id) {
                patch.warehouse_id
            } else {
                1
            };
            let clean_reason = if patch.reason.trim().is_empty() {
                "catalog_edit"
            } else {
                patch.reason.trim()
            };
            let ins_mov = self
                .db
                .prepare("INSERT INTO inventory_movements VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
            conn.execute_prepared(
                &ins_mov,
                &[
                    Value::Int64(mov_id),
                    Value::Int64(product_id),
                    Value::Int64(wh_id),
                    Value::Int64(delta),
                    Value::text(clean_reason),
                    Value::Int64(0),
                    Value::Int64(now_ms()),
                ],
            )?;
        }

        conn.commit()?;
        traces.push(QueryTrace {
            sql: format!("BEGIN; UPDATE products ({product_id}); COMMIT"),
            ms: t_tx.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t_tx),
            rows: if delta != 0 { 2 } else { 1 },
            ..Default::default()
        });

        Ok(Ok(json!({
            "product_id": product_id,
            "sku": next_sku,
            "name": next_name,
            "category_id": next_cat,
            "brand": next_brand,
            "price_cents": next_price,
            "warranty_months": next_warranty,
            "color": next_color,
            "tags": next_tags,
            "specs": next_specs_val,
            "stock": next_stock,
            "in_stock": next_stock > 0,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }

    /// Returns a 360° Customer view: profile, lifetime spend stats, full order history with
    /// purchased products, and chronological behavioral `product_events` timeline for `user_id`.
    pub fn admin_customer_detail(&self, user_id: i64) -> Result<Option<serde_json::Value>> {
        let mut traces = Vec::new();
        let u_rs = self.timed_query(
            &format!(
                "SELECT u.id, u.email, u.name, u.city, u.signup_week, \
                        p.role, p.status, p.loyalty_tier, p.address, p.country \
                 FROM users u \
                 JOIN user_profiles p ON p.user_id = u.id \
                 WHERE u.id = {user_id}"
            ),
            &mut traces,
        )?;
        let Some(u) = u_rs.iter().next() else {
            return Ok(None);
        };

        let profile = json!({
            "id": user_id,
            "name": u.get_str("name")?,
            "email": u.get_str("email")?,
            "city": u.get_str("city")?,
            "country": u.get_str("country")?,
            "address": u.get_str("address")?,
            "role": u.get_str("role")?,
            "status": u.get_str("status")?,
            "loyalty_tier": u.get_str("loyalty_tier")?,
            "signup_week": u.get_i64("signup_week")?,
        });

        // Full order history for this customer via idx_orders_user.
        let ord_rs = self.timed_query(
            &format!(
                "SELECT id, status, total_cents, week, created_at_ms \
                 FROM orders WHERE user_id = {user_id} \
                 ORDER BY created_at_ms DESC LIMIT 100"
            ),
            &mut traces,
        )?;
        let mut order_ids = Vec::with_capacity(ord_rs.len());
        let mut active_orders = 0i64;
        let mut cancelled_orders = 0i64;
        let mut total_spend_cents = 0i64;
        let mut last_order_ms = 0i64;
        for row in ord_rs.iter() {
            let oid = row.get_i64("id")?.unwrap_or(0);
            let st = row.get_str("status")?.unwrap_or("paid");
            let tot = row.get_i64("total_cents")?.unwrap_or(0);
            let ts = row.get_i64("created_at_ms")?.unwrap_or(0);
            order_ids.push(oid);
            if ts > last_order_ms {
                last_order_ms = ts;
            }
            if st == "cancelled" {
                cancelled_orders += 1;
            } else {
                active_orders += 1;
                total_spend_cents += tot;
            }
        }

        // Load line items + product names for these orders.
        let mut items_by_order: BTreeMap<i64, Vec<serde_json::Value>> = BTreeMap::new();
        if !order_ids.is_empty() {
            let in_list: Vec<String> = order_ids.iter().map(ToString::to_string).collect();
            let item_rs = self.timed_query(
                &format!(
                    "SELECT oi.order_id, oi.product_id, oi.qty, oi.unit_price_cents, oi.line_total_cents, \
                            p.sku, p.name \
                     FROM order_items oi \
                     JOIN products p ON p.id = oi.product_id \
                     WHERE oi.order_id IN ({})",
                    in_list.join(", ")
                ),
                &mut traces,
            )?;
            for ir in item_rs.iter() {
                let oid = ir.get_i64("order_id")?.unwrap_or(0);
                items_by_order.entry(oid).or_default().push(json!({
                    "product_id": ir.get_i64("product_id")?,
                    "sku": ir.get_str("sku")?,
                    "name": ir.get_str("name")?,
                    "qty": ir.get_i64("qty")?,
                    "unit_price_cents": ir.get_i64("unit_price_cents")?,
                    "line_total_cents": ir.get_i64("line_total_cents")?,
                }));
            }
        }

        let mut orders = Vec::with_capacity(ord_rs.len());
        for row in ord_rs.iter() {
            let oid = row.get_i64("id")?.unwrap_or(0);
            orders.push(json!({
                "id": oid,
                "status": row.get_str("status")?,
                "total_cents": row.get_i64("total_cents")?,
                "created_at_ms": row.get_i64("created_at_ms")?.unwrap_or(0),
                "items": items_by_order.remove(&oid).unwrap_or_default(),
            }));
        }

        // Behavioral event timeline for this customer via idx_prod_events_user.
        let ev_rs = self.timed_query(
            &format!(
                "SELECT id, session_id, event_type, page_path, category_id, product_id, order_id, detail_json, created_at_ms \
                 FROM product_events \
                 WHERE user_id = {user_id} \
                 ORDER BY created_at_ms DESC LIMIT 100"
            ),
            &mut traces,
        )?;
        let mut events = Vec::with_capacity(ev_rs.len());
        for er in ev_rs.iter() {
            let detail_raw = er.get_str("detail_json")?.unwrap_or("{}");
            let detail: serde_json::Value =
                serde_json::from_str(detail_raw).unwrap_or_else(|_| json!({}));
            events.push(json!({
                "id": er.get_i64("id")?,
                "session_id": er.get_str("session_id")?,
                "event_type": er.get_str("event_type")?,
                "page_path": er.get_str("page_path")?,
                "category_id": er.get_i64("category_id")?,
                "product_id": er.get_i64("product_id")?,
                "order_id": er.get_i64("order_id")?,
                "detail": detail,
                "created_at_ms": er.get_i64("created_at_ms")?,
            }));
        }

        let aov_cents = if active_orders > 0 {
            total_spend_cents / active_orders
        } else {
            0
        };

        Ok(Some(json!({
            "customer": profile,
            "stats": {
                "active_orders": active_orders,
                "cancelled_orders": cancelled_orders,
                "total_orders": active_orders + cancelled_orders,
                "total_spend_cents": total_spend_cents,
                "aov_cents": aov_cents,
                "last_order_ms": last_order_ms,
                "events_count": events.len(),
            },
            "orders": orders,
            "events": events,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        })))
    }
}
