//! Admin users, roles, and 360-degree customer detail endpoints.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::time::Instant;

use rizzdb::{Result, Value};
use serde_json::json;

use super::*;
use crate::shop::{QueryTrace, ShopApp, sql_escape};

impl ShopApp {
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
                "page_path": crate::http::sanitize_page_path(er.get_str("page_path")?.unwrap_or("/")),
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
