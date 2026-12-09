//! Admin order lifecycle and shipment logistics endpoints.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Result, Value};
use serde_json::json;

use super::*;
use crate::seed::{CARRIERS, WAREHOUSES};
use crate::shop::{QueryTrace, ShopApp, sql_escape};

impl ShopApp {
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
}
