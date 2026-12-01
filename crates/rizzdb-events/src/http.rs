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

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;

use crate::{CohortQuery, EventExpr, EventStore};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 64;

/// Embedded HTTP/1.1 keep-alive server exposing an [`EventStore`] over JSON.
pub struct EventHttpServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl EventHttpServer {
    /// Binds to `addr` (use `"127.0.0.1:0"` for an ephemeral port) and starts serving `store`
    /// on a background accept thread.
    ///
    /// # Errors
    ///
    /// Returns any TCP bind error.
    #[allow(clippy::disallowed_methods)] // OS TCP server threads live outside deterministic simulation
    pub fn bind(addr: &str, store: Arc<EventStore>) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                        let st = Arc::clone(&store);
                        let st_stop = Arc::clone(&stop);
                        workers.push(thread::spawn(move || {
                            handle_connection(stream, st, st_stop)
                        }));
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
                workers.retain(|w| !w.is_finished());
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Ok(Self {
            addr: local_addr,
            shutdown,
            accept_thread: Some(handle),
        })
    }

    /// Actual bound socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signals shutdown and joins the accept thread and active workers.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for EventHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(stream: TcpStream, store: Arc<EventStore>, stop: Arc<AtomicBool>) {
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut writer = writer_stream;

    let mut line = String::new();
    while !stop.load(Ordering::Acquire) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
        let req_line = line.trim_end_matches(['\r', '\n']);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let path = parts.next().unwrap_or("").to_owned();
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");

        let mut content_len: usize = 0;
        let mut header_count = 0usize;
        let mut bad_headers = false;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    close_conn = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => return,
            }
            let hdr = line.trim_end_matches(['\r', '\n']);
            if hdr.is_empty() {
                break;
            }
            header_count += 1;
            if header_count > MAX_HEADER_LINES {
                bad_headers = true;
                break;
            }
            if let Some((k, v)) = hdr.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    match v.parse::<usize>() {
                        Ok(n) if n <= MAX_BODY_BYTES => content_len = n,
                        _ => {
                            bad_headers = true;
                            break;
                        }
                    }
                } else if k.eq_ignore_ascii_case("connection") {
                    if v.eq_ignore_ascii_case("close") {
                        close_conn = true;
                    } else if v.eq_ignore_ascii_case("keep-alive") {
                        close_conn = false;
                    }
                }
            }
        }
        if bad_headers {
            let _ = write_json(
                &mut writer,
                400,
                "Bad Request",
                &json!({"error": "invalid or oversized headers"}),
                true,
            );
            break;
        }

        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            break;
        }

        let (status, reason, payload) = dispatch(&store, &method, &path, &body);
        if write_json(&mut writer, status, reason, &payload, close_conn).is_err() {
            break;
        }
        if close_conn {
            break;
        }
    }
}

fn write_json(
    w: &mut TcpStream,
    status: u16,
    reason: &str,
    payload: &serde_json::Value,
    close: bool,
) -> io::Result<()> {
    let body = payload.to_string();
    let conn = if close { "close" } else { "keep-alive" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(body.as_bytes());
    w.write_all(&frame)?;
    w.flush()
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
    (200, "OK", json!({"count": store.count(&expr)}))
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
    (
        200,
        "OK",
        json!({"contains": store.contains(&expr, user_id)}),
    )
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
    let tbl = store.cohort(&CohortQuery {
        base_event: base_event.to_owned(),
        target_event: target_event.to_owned(),
        start_bucket,
        num_cohorts,
        window,
    });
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
