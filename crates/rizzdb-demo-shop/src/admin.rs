//! Complete e-shop operational workflows and administration backend:
//! persistent cart, full order lifecycle with stock release and audit trail,
//! warehouse inventory ledger, shipment logistics, product reviews with moderation,
//! user/role management, and real-time zero-ETL admin HTAP analytics.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Result, Value};
use serde_json::json;

use crate::seed::{CARRIERS, WAREHOUSES};
use crate::shop::{QueryTrace, ShopApp, sql_escape};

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

impl ShopApp {
    fn timed_query(&self, sql: &str, traces: &mut Vec<QueryTrace>) -> Result<rizzdb::QueryRows> {
        let t0 = Instant::now();
        let (res, profile) = rizzdb::profile::capture(|| self.db.query_with_stats(sql));
        let (rs, stats) = res?;
        traces.push(QueryTrace {
            sql: sql.to_owned(),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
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
            "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, \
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

    /// Lists published reviews and rating histogram for `product_id`.
    pub fn list_product_reviews(&self, product_id: i64, limit: usize) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 50);
        let sql = format!(
            "SELECT r.id, r.product_id, r.user_id, r.rating, r.title, r.body, \
                    r.verified_purchase, r.status, r.created_at_ms, \
                    u.name AS user_name, u.city AS user_city \
             FROM reviews r \
             JOIN users u ON u.id = r.user_id \
             WHERE r.product_id = {product_id} AND r.status = 'published' \
             ORDER BY r.id DESC LIMIT {lim}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut reviews = Vec::with_capacity(rs.len());
        let mut hist = [0usize; 5];
        let mut sum_r = 0i64;
        for row in rs.iter() {
            let rating = row.get_i64("rating")?.unwrap_or(5).clamp(1, 5);
            hist[(rating - 1) as usize] += 1;
            sum_r += rating;
            reviews.push(json!({
                "id": row.get_i64("id")?,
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
        let avg = if reviews.is_empty() {
            0.0
        } else {
            ((sum_r as f64 / reviews.len() as f64) * 10.0).round() / 10.0
        };
        Ok(json!({
            "product_id": product_id,
            "count": reviews.len(),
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

    /// Lists users joined with `user_profiles` and lifetime order totals.
    pub fn admin_list_users(
        &self,
        role: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        page: usize,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let page = page.max(1);
        let offset = (page - 1) * lim;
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
        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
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
        let total_pages = total.div_ceil(lim).max(1);

        let sql = format!(
            "SELECT u.id, u.email, u.name, u.city, u.signup_week, \
                    up.role, up.status, up.loyalty_tier, up.country, up.address \
             FROM users u \
             JOIN user_profiles up ON up.user_id = u.id{where_clause} \
             ORDER BY u.id ASC LIMIT {lim} OFFSET {offset}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut ids = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            if let Some(id) = row.get_i64("id")? {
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

        let mut users = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            let id = row.get_i64("id")?.unwrap_or(0);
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
        Ok(json!({
            "page": page,
            "limit": lim,
            "total": total,
            "total_pages": total_pages,
            "users": users,
            "queries": traces.iter().map(QueryTrace::to_json).collect::<Vec<_>>(),
        }))
    }

    /// Updates a user's role, account status, and/or loyalty tier.
    pub fn admin_update_user(
        &self,
        user_id: i64,
        role: Option<&str>,
        status: Option<&str>,
        loyalty_tier: Option<&str>,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        if let Some(r) = role
            && !matches!(r, "customer" | "staff" | "admin")
        {
            return Ok(Err(format!("invalid role '{r}'")));
        }
        if let Some(s) = status
            && !matches!(s, "active" | "suspended")
        {
            return Ok(Err(format!("invalid status '{s}'")));
        }
        if let Some(t) = loyalty_tier
            && !matches!(t, "bronze" | "silver" | "gold" | "platinum")
        {
            return Ok(Err(format!("invalid loyalty_tier '{t}'")));
        }

        let t0 = Instant::now();
        let mut conn = self.db.connect();
        conn.begin()?;
        let cur = conn.query(&format!(
            "SELECT role, status, loyalty_tier FROM user_profiles WHERE user_id = {user_id}"
        ))?;
        if cur.is_empty() {
            let _ = conn.rollback();
            return Ok(Err(format!("user {user_id} not found")));
        }
        let r0 = cur.row(0);
        let new_role = role.unwrap_or(r0.get_str("role")?.unwrap_or("customer"));
        let new_status = status.unwrap_or(r0.get_str("status")?.unwrap_or("active"));
        let new_tier = loyalty_tier.unwrap_or(r0.get_str("loyalty_tier")?.unwrap_or("bronze"));

        let upd = self.db.prepare(
            "UPDATE user_profiles SET role = $1, status = $2, loyalty_tier = $3 WHERE user_id = $4",
        )?;
        conn.execute_prepared(
            &upd,
            &[
                Value::text(new_role),
                Value::text(new_status),
                Value::text(new_tier),
                Value::Int64(user_id),
            ],
        )?;
        conn.commit()?;
        let trace = QueryTrace {
            sql: format!(
                "UPDATE user_profiles SET role='{new_role}', status='{new_status}', loyalty_tier='{new_tier}' WHERE user_id={user_id}"
            ),
            ms: t0.elapsed().as_secs_f64() * 1_000.0,
            start_unix_ns: crate::otel::unix_ns_at(t0),
            rows: 1,
            ..Default::default()
        };
        Ok(Ok(json!({
            "user_id": user_id,
            "role": new_role,
            "status": new_status,
            "loyalty_tier": new_tier,
            "queries": [trace.to_json()],
        })))
    }

    // ==================== ADMIN ORDERS & FULL LIFECYCLE ====================

    /// Lists orders for the admin console with customer name, shipment summary, and next actions.
    pub fn admin_list_orders(
        &self,
        status: Option<&str>,
        user_id: Option<i64>,
        page: usize,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let page = page.max(1);
        let offset = (page - 1) * lim;
        let mut conds = Vec::new();
        if let Some(st) = status.filter(|s| !s.is_empty()) {
            conds.push(format!("o.status = '{}'", sql_escape(st)));
        }
        if let Some(uid) = user_id {
            conds.push(format!("o.user_id = {uid}"));
        }
        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
        let cnt_sql = format!("SELECT COUNT(*) AS cnt FROM orders o{where_clause}");
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let total_pages = total.div_ceil(lim).max(1);

        let sql = format!(
            "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, \
                    u.name AS user_name, u.city AS user_city \
             FROM orders o \
             JOIN users u ON u.id = o.user_id{where_clause} \
             ORDER BY o.id DESC LIMIT {lim} OFFSET {offset}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut order_ids = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            if let Some(id) = row.get_i64("id")? {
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
                shipments_by_order.insert(
                    oid,
                    json!({
                        "id": row.get_i64("id")?,
                        "carrier": row.get_str("carrier")?,
                        "tracking_no": row.get_str("tracking_no")?,
                        "status": row.get_str("status")?,
                        "warehouse_id": row.get_i64("warehouse_id")?,
                    }),
                );
            }
        }
        let mut orders = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            let oid = row.get_i64("id")?.unwrap_or(0);
            let st = row.get_str("status")?.unwrap_or("paid");
            orders.push(json!({
                "id": oid,
                "user_id": row.get_i64("user_id")?,
                "user_name": row.get_str("user_name")?,
                "user_city": row.get_str("user_city")?,
                "status": st,
                "total_cents": row.get_i64("total_cents")?,
                "week": row.get_i64("week")?,
                "shipment": shipments_by_order.get(&oid).cloned().unwrap_or(serde_json::Value::Null),
                "allowed_transitions": allowed_next_statuses(st),
            }));
        }
        Ok(json!({
            "page": page,
            "limit": lim,
            "total": total,
            "total_pages": total_pages,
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
        page: usize,
        limit: usize,
        mov_page: usize,
        mov_limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let page = page.max(1);
        let offset = (page - 1) * lim;
        let m_lim = mov_limit.clamp(1, 100);
        let m_page = mov_page.max(1);
        let m_offset = (m_page - 1) * m_lim;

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

        let mut p_conds = Vec::new();
        if low_stock_only {
            p_conds.push("stock <= 10".to_owned());
        }
        if let Some(search) = q.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(pid) = search.parse::<i64>() {
                p_conds.push(format!("id = {pid}"));
            } else {
                let pat = sql_escape(search);
                p_conds.push(format!("(sku LIKE '%{pat}%' OR name LIKE '%{pat}%')"));
            }
        }
        let p_where = if p_conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", p_conds.join(" AND "))
        };
        let p_cnt_sql = format!("SELECT COUNT(*) AS cnt FROM products{p_where}");
        let p_cnt_rs = self.timed_query(&p_cnt_sql, &mut traces)?;
        let total = p_cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let total_pages = total.div_ceil(lim).max(1);

        let p_sql = format!(
            "SELECT id, sku, name, brand, price_cents, stock, in_stock \
             FROM products{p_where} \
             ORDER BY stock ASC, id ASC LIMIT {lim} OFFSET {offset}"
        );
        let p_rs = self.timed_query(&p_sql, &mut traces)?;
        let mut products = Vec::with_capacity(p_rs.len());
        for row in p_rs.iter() {
            products.push(json!({
                "id": row.get_i64("id")?,
                "sku": row.get_str("sku")?,
                "name": row.get_str("name")?,
                "brand": row.get_str("brand")?,
                "price_cents": row.get_i64("price_cents")?,
                "stock": row.get_i64("stock")?,
                "in_stock": row.get_bool("in_stock")?,
            }));
        }

        let mov_where = warehouse_id
            .map(|w| format!(" WHERE m.warehouse_id = {w}"))
            .unwrap_or_default();
        let mov_cnt_sql = format!("SELECT COUNT(*) AS cnt FROM inventory_movements m{mov_where}");
        let mov_cnt_rs = self.timed_query(&mov_cnt_sql, &mut traces)?;
        let mov_total = mov_cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let mov_total_pages = mov_total.div_ceil(m_lim).max(1);

        let mov_sql = format!(
            "SELECT m.id, m.product_id, m.warehouse_id, m.delta_qty, m.reason, \
                    m.ref_order_id, m.created_at_ms, p.sku, p.name AS product_name, \
                    w.code AS warehouse_code \
             FROM inventory_movements m \
             JOIN products p ON p.id = m.product_id \
             JOIN warehouses w ON w.id = m.warehouse_id{mov_where} \
             ORDER BY m.id DESC LIMIT {m_lim} OFFSET {m_offset}"
        );
        let mov_rs = self.timed_query(&mov_sql, &mut traces)?;
        let mut movements = Vec::with_capacity(mov_rs.len());
        for row in mov_rs.iter() {
            movements.push(json!({
                "id": row.get_i64("id")?,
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

        Ok(json!({
            "page": page,
            "limit": lim,
            "total": total,
            "total_pages": total_pages,
            "mov_page": m_page,
            "mov_limit": m_lim,
            "mov_total": mov_total,
            "mov_total_pages": mov_total_pages,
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
        page: usize,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let page = page.max(1);
        let offset = (page - 1) * lim;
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
        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
        let cnt_sql = format!("SELECT COUNT(*) AS cnt FROM shipments s{where_clause}");
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let total_pages = total.div_ceil(lim).max(1);

        let sql = format!(
            "SELECT s.id, s.order_id, s.warehouse_id, s.carrier, s.tracking_no, \
                    s.status, s.shipped_at_ms, s.delivered_at_ms, s.updated_at_ms, \
                    w.code AS warehouse_code, o.status AS order_status, o.total_cents \
             FROM shipments s \
             JOIN warehouses w ON w.id = s.warehouse_id \
             JOIN orders o ON o.id = s.order_id{where_clause} \
             ORDER BY s.id DESC LIMIT {lim} OFFSET {offset}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut shipments = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            shipments.push(json!({
                "id": row.get_i64("id")?,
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
        Ok(json!({
            "page": page,
            "limit": lim,
            "total": total,
            "total_pages": total_pages,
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
        page: usize,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let mut traces = Vec::new();
        let lim = limit.clamp(1, 100);
        let page = page.max(1);
        let offset = (page - 1) * lim;
        let mut conds = Vec::new();
        if let Some(st) = status.filter(|s| !s.is_empty()) {
            conds.push(format!("r.status = '{}'", sql_escape(st)));
        }
        if let Some(mr) = min_rating {
            conds.push(format!("r.rating >= {mr}"));
        }
        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        };
        let cnt_sql = format!("SELECT COUNT(*) AS cnt FROM reviews r{where_clause}");
        let cnt_rs = self.timed_query(&cnt_sql, &mut traces)?;
        let total = cnt_rs
            .iter()
            .next()
            .and_then(|r| r.get_i64("cnt").ok().flatten())
            .unwrap_or(0)
            .max(0) as usize;
        let total_pages = total.div_ceil(lim).max(1);

        let sql = format!(
            "SELECT r.id, r.product_id, r.user_id, r.rating, r.title, r.body, \
                    r.verified_purchase, r.status, r.created_at_ms, \
                    p.sku, p.name AS product_name, u.name AS user_name \
             FROM reviews r \
             JOIN products p ON p.id = r.product_id \
             JOIN users u ON u.id = r.user_id{where_clause} \
             ORDER BY r.id DESC LIMIT {lim} OFFSET {offset}"
        );
        let rs = self.timed_query(&sql, &mut traces)?;
        let mut reviews = Vec::with_capacity(rs.len());
        for row in rs.iter() {
            reviews.push(json!({
                "id": row.get_i64("id")?,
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
        Ok(json!({
            "page": page,
            "limit": lim,
            "total": total,
            "total_pages": total_pages,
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
}
