//! Lightweight HTTP/1.1 keep-alive JSON server over [`EventStore`] (zero new dependencies).
//!
//! Endpoints:
//! - `GET  /health`     → `{"ok":true,"cached_buckets":N,"evictions":M}`
//! - `POST /mark`       → `{"event":"...","bucket":0,"user_id":1}` → `{"added":true|false}`
//! - `POST /mark_batch` → `{"marks":[["event",0,1], ...]}` → `{"added":N}`
//! - `POST /unmark`     → `{"event":"...","bucket":0,"user_id":1}` → `{"removed":true|false}`
//! - `POST /flush`      → `{"ok":true}`
//! - `POST /count`      → `{"expr": ...}` → `{"count":N}`
//! - `POST /contains`   → `{"expr": ..., "user_id": 1}` → `{"contains":true|false}`
//! - `POST /cohort`     → `{"base_event":"...","target_event":"...","start_bucket":0,"num_cohorts":12,"window":8}`

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use rizzdb_core::Error;
use rizzdb_http::{HttpResponse, HttpServer, HttpServerConfig};
use serde_json::json;

use crate::{CohortQuery, EventExpr, EventStore};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Embedded HTTP/1.1 keep-alive server exposing an [`EventStore`] over JSON.
pub struct EventHttpServer {
    inner: HttpServer,
}

impl EventHttpServer {
    /// Binds to `addr` (use `"127.0.0.1:0"` for an ephemeral port) and starts serving `store`
    /// on a bounded background HTTP/1.1 server ([`rizzdb_http::HttpServer`]).
    ///
    /// # Errors
    ///
    /// Returns any TCP bind error.
    pub fn bind(addr: &str, store: Arc<EventStore>) -> io::Result<Self> {
        let config = HttpServerConfig {
            max_body_bytes: MAX_BODY_BYTES,
            ..HttpServerConfig::default()
        };
        let inner = HttpServer::bind(addr, config, move |req| {
            let (status, reason, payload) = dispatch(&store, &req.method, &req.path, &req.body);
            HttpResponse::json(status, reason, payload.to_string())
        })?;
        Ok(Self { inner })
    }

    /// Actual bound socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }

    /// Signals shutdown and joins the accept thread and active workers.
    pub fn shutdown(self) {
        self.inner.shutdown();
    }
}

fn store_err(e: Error) -> (u16, &'static str, serde_json::Value) {
    match e {
        Error::InvalidQuery { message } => (400, "Bad Request", json!({"error": message})),
        other => (
            500,
            "Internal Server Error",
            json!({"error": other.to_string()}),
        ),
    }
}

fn dispatch(
    store: &EventStore,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, &'static str, serde_json::Value) {
    match (method, path) {
        ("GET", "/health") => (
            200,
            "OK",
            json!({
                "ok": true,
                "table": store.table_name(),
                "cached_buckets": store.cached_buckets(),
                "evictions": store.evictions(),
            }),
        ),
        ("POST", "/flush") => match store.flush() {
            Ok(()) => (200, "OK", json!({"ok": true})),
            Err(e) => (
                500,
                "Internal Server Error",
                json!({"error": e.to_string()}),
            ),
        },
        ("POST", "/mark") => handle_mark(store, body),
        ("POST", "/mark_batch") => handle_mark_batch(store, body),
        ("POST", "/unmark") => handle_unmark(store, body),
        ("POST", "/count") => handle_count(store, body),
        ("POST", "/contains") => handle_contains(store, body),
        ("POST", "/cohort") => handle_cohort(store, body),
        _ => (
            404,
            "Not Found",
            json!({"error": format!("unknown route {method} {path}")}),
        ),
    }
}

fn parse_body(body: &[u8]) -> Result<serde_json::Value, (u16, &'static str, serde_json::Value)> {
    serde_json::from_slice(body).map_err(|e| {
        (
            400,
            "Bad Request",
            json!({"error": format!("invalid JSON: {e}")}),
        )
    })
}

fn bad_req(msg: impl Into<String>) -> (u16, &'static str, serde_json::Value) {
    (400, "Bad Request", json!({"error": msg.into()}))
}

fn handle_mark(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(event) = val.get("event").and_then(serde_json::Value::as_str) else {
        return bad_req("missing string field 'event'");
    };
    let Some(bucket) = val.get("bucket").and_then(serde_json::Value::as_i64) else {
        return bad_req("missing integer field 'bucket'");
    };
    let Some(user_id) = val.get("user_id").and_then(serde_json::Value::as_u64) else {
        return bad_req("missing u64 field 'user_id'");
    };
    match store.mark(event, bucket, user_id) {
        Ok(added) => (200, "OK", json!({"added": added})),
        Err(e) => (400, "Bad Request", json!({"error": e.to_string()})),
    }
}

fn handle_mark_batch(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(arr) = val.get("marks").and_then(serde_json::Value::as_array) else {
        return bad_req("missing array field 'marks'");
    };
    let mut parsed: Vec<(&str, i64, u64)> = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(t) = item.as_array() else {
            return bad_req("each mark must be [event, bucket, user_id]");
        };
        if t.len() != 3 {
            return bad_req("each mark must have 3 elements [event, bucket, user_id]");
        }
        let (Some(ev), Some(b), Some(u)) = (t[0].as_str(), t[1].as_i64(), t[2].as_u64()) else {
            return bad_req("each mark must be [string, i64, u64]");
        };
        parsed.push((ev, b, u));
    }
    match store.mark_batch(&parsed) {
        Ok(added) => (200, "OK", json!({"added": added})),
        Err(e) => (400, "Bad Request", json!({"error": e.to_string()})),
    }
}

fn handle_unmark(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(event) = val.get("event").and_then(serde_json::Value::as_str) else {
        return bad_req("missing string field 'event'");
    };
    let Some(bucket) = val.get("bucket").and_then(serde_json::Value::as_i64) else {
        return bad_req("missing integer field 'bucket'");
    };
    let Some(user_id) = val.get("user_id").and_then(serde_json::Value::as_u64) else {
        return bad_req("missing u64 field 'user_id'");
    };
    match store.unmark(event, bucket, user_id) {
        Ok(removed) => (200, "OK", json!({"removed": removed})),
        Err(e) => (400, "Bad Request", json!({"error": e.to_string()})),
    }
}

fn handle_count(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let expr_val = val.get("expr").unwrap_or(&val);
    let expr = match parse_expr(expr_val, 0) {
        Ok(e) => e,
        Err(msg) => return bad_req(msg),
    };
    match store.count(&expr) {
        Ok(c) => (200, "OK", json!({"count": c})),
        Err(e) => store_err(e),
    }
}

fn handle_contains(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(expr_val) = val.get("expr") else {
        return bad_req("missing field 'expr'");
    };
    let Some(user_id) = val.get("user_id").and_then(serde_json::Value::as_u64) else {
        return bad_req("missing u64 field 'user_id'");
    };
    let expr = match parse_expr(expr_val, 0) {
        Ok(e) => e,
        Err(msg) => return bad_req(msg),
    };
    match store.contains(&expr, user_id) {
        Ok(v) => (200, "OK", json!({"contains": v})),
        Err(e) => store_err(e),
    }
}

fn handle_cohort(store: &EventStore, body: &[u8]) -> (u16, &'static str, serde_json::Value) {
    let val = match parse_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(base_event) = val.get("base_event").and_then(serde_json::Value::as_str) else {
        return bad_req("missing string field 'base_event'");
    };
    let Some(target_event) = val.get("target_event").and_then(serde_json::Value::as_str) else {
        return bad_req("missing string field 'target_event'");
    };
    let Some(start_bucket) = val.get("start_bucket").and_then(serde_json::Value::as_i64) else {
        return bad_req("missing integer field 'start_bucket'");
    };
    let Some(num_cohorts) = val
        .get("num_cohorts")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
    else {
        return bad_req("missing usize field 'num_cohorts'");
    };
    let Some(window) = val
        .get("window")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
    else {
        return bad_req("missing usize field 'window'");
    };
    if num_cohorts > 10_000 || window > 10_000 {
        return bad_req("cohort dimensions exceed safety bound (10_000)");
    }
    let tbl = match store.cohort(&CohortQuery {
        base_event: base_event.to_owned(),
        target_event: target_event.to_owned(),
        start_bucket,
        num_cohorts,
        window,
    }) {
        Ok(t) => t,
        Err(e) => return store_err(e),
    };
    let rows: Vec<serde_json::Value> = tbl
        .rows
        .into_iter()
        .map(|r| {
            json!({
                "bucket": r.bucket,
                "base_count": r.base_count,
                "retained": r.retained,
            })
        })
        .collect();
    (
        200,
        "OK",
        json!({
            "base_event": tbl.base_event,
            "target_event": tbl.target_event,
            "rows": rows,
        }),
    )
}

fn parse_expr(v: &serde_json::Value, depth: usize) -> Result<EventExpr, String> {
    if depth > 64 {
        return Err("expression nesting exceeds depth limit (64)".to_owned());
    }
    let obj = v
        .as_object()
        .ok_or_else(|| "EventExpr must be a JSON object".to_owned())?;
    if let (Some(ev), Some(b)) = (
        obj.get("event").and_then(serde_json::Value::as_str),
        obj.get("bucket").and_then(serde_json::Value::as_i64),
    ) {
        return Ok(EventExpr::event(ev, b));
    }
    if let Some(any) = obj.get("any_bucket").and_then(serde_json::Value::as_object) {
        let ev = any
            .get("event")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "any_bucket.event must be a string".to_owned())?;
        let start = any
            .get("start")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| "any_bucket.start must be an integer".to_owned())?;
        let end = any
            .get("end")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| "any_bucket.end must be an integer".to_owned())?;
        return Ok(EventExpr::any_bucket(ev, start..end));
    }
    for (op, ctor) in [
        (
            "and",
            EventExpr::and as fn(EventExpr, EventExpr) -> EventExpr,
        ),
        ("or", EventExpr::or),
        ("xor", EventExpr::xor),
        ("and_not", EventExpr::and_not),
    ] {
        if let Some(pair) = obj.get(op).and_then(serde_json::Value::as_array) {
            if pair.len() != 2 {
                return Err(format!("{op} requires exactly 2 operands"));
            }
            let a = parse_expr(&pair[0], depth + 1)?;
            let b = parse_expr(&pair[1], depth + 1)?;
            return Ok(ctor(a, b));
        }
    }
    Err(
        "invalid EventExpr object (expected event/bucket, any_bucket, and, or, xor, or and_not)"
            .to_owned(),
    )
}
