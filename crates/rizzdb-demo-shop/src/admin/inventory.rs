//! Admin warehouse inventory ledger and review moderation endpoints.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Expr, FacetQuery, Order, Result, Value};
use serde_json::json;

use super::*;
use crate::seed::WAREHOUSES;
use crate::shop::{QueryTrace, ShopApp, sql_escape};

impl ShopApp {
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
}
