//! Complete e-shop operational workflows and administration backend:
//! persistent cart, full order lifecycle with stock release and audit trail,
//! warehouse inventory ledger, shipment logistics, product reviews with moderation,
//! user/role management, and real-time zero-ETL admin HTAP analytics.
#![allow(clippy::disallowed_methods)] // wall-clock latency measurements for UI inspector and OTel

use std::time::Instant;

use rizzdb::Result;

use crate::shop::{QueryTrace, ShopApp};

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
}

mod dashboard;
mod inventory;
mod orders;
mod products;
mod storefront;
mod users;
