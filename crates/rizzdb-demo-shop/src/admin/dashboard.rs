//! Admin overview, product journey tracking, and HTAP dashboard analytics.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{FacetQuery, Result, Value};
use serde_json::json;

use super::*;
use crate::seed::CATEGORIES;
use crate::shop::{QueryTrace, ShopApp};

impl ShopApp {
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
        let path = crate::http::sanitize_page_path(page_path.trim());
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
            let path = crate::http::sanitize_page_path(row.get_str("page_path")?.unwrap_or("/"))
                .to_owned();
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
            let path = crate::http::sanitize_page_path(row.get_str("page_path")?.unwrap_or("/"));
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
}
