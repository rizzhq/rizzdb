//! Customer storefront session, cart, order cancel, and product reviews.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Result, Value};
use serde_json::json;

use super::*;
use crate::shop::{QueryTrace, ShopApp};

impl ShopApp {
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

    pub(super) fn recompute_product_rating_in_tx(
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
}
