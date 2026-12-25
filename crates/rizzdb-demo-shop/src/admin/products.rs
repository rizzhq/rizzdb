//! Admin catalog product listing, inspection, and mutation endpoints.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb::{Result, Value};
use serde_json::json;

use super::*;
use crate::seed::{BRANDS, CATEGORIES, WAREHOUSES};
use crate::shop::{QueryTrace, ShopApp};

impl ShopApp {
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
        let next_specs_json = rizzdb::Json::parse(&next_specs_val.to_string())?;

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
}
