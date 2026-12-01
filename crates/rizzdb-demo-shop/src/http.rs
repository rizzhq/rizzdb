//! Zero-dependency HTTP/1.1 keep-alive server for the Demo E-shop UI and JSON API.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;

use crate::shop::{ProductFilter, ShopApp};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 64;
const UI_HTML: &str = include_str!("ui.html");

/// Embedded HTTP/1.1 keep-alive server serving the Demo E-shop UI and `/api/*` endpoints.
pub struct DemoHttpServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl DemoHttpServer {
    /// Binds to `addr` (e.g. `"0.0.0.0:8080"` or `"127.0.0.1:0"`) and starts serving `app`.
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    #[allow(clippy::disallowed_methods)] // OS TCP server threads live outside deterministic simulation
    pub fn bind(addr: &str, app: Arc<ShopApp>) -> io::Result<Self> {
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
                        let a = Arc::clone(&app);
                        let st_stop = Arc::clone(&stop);
                        workers.push(thread::spawn(move || {
                            handle_connection(stream, a, st_stop);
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

impl Drop for DemoHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

enum ResponseBody {
    Html(&'static str),
    Json(serde_json::Value),
}

fn handle_connection(stream: TcpStream, app: Arc<ShopApp>, stop: Arc<AtomicBool>) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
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
        let raw_target = parts.next().unwrap_or("/").to_owned();
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");

        let mut content_len = 0usize;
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
            let _ = write_resp(
                &mut writer,
                400,
                "Bad Request",
                ResponseBody::Json(json!({"error": "invalid headers"})),
                true,
            );
            break;
        }

        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            break;
        }

        let (path, query_str) = raw_target
            .split_once('?')
            .unwrap_or((raw_target.as_str(), ""));
        let query = parse_query(query_str);
        let (status, reason, resp_body) = dispatch(&app, &method, path, &query, &body);
        if write_resp(&mut writer, status, reason, resp_body, close_conn).is_err() {
            break;
        }
        if close_conn {
            break;
        }
    }
}

fn write_resp(
    w: &mut TcpStream,
    status: u16,
    reason: &str,
    body: ResponseBody,
    close: bool,
) -> io::Result<()> {
    let (ctype, bytes): (&str, Vec<u8>) = match body {
        ResponseBody::Html(s) => ("text/html; charset=utf-8", s.as_bytes().to_vec()),
        ResponseBody::Json(v) => ("application/json", v.to_string().into_bytes()),
    };
    let conn = if close { "close" } else { "keep-alive" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        bytes.len()
    );
    let mut frame = Vec::with_capacity(header.len() + bytes.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&bytes);
    w.write_all(&frame)?;
    w.flush()
}

fn dispatch(
    app: &ShopApp,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &[u8],
) -> (u16, &'static str, ResponseBody) {
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => (200, "OK", ResponseBody::Html(UI_HTML)),
        ("GET", "/api/health") => json_result(app.health()),
        ("GET", "/api/products") => {
            let filter = ProductFilter {
                category_id: query.get("category").and_then(|s| s.parse().ok()),
                brand: query.get("brand").cloned(),
                in_stock: query.get("in_stock").and_then(|s| match s.as_str() {
                    "true" | "1" => Some(true),
                    "false" | "0" => Some(false),
                    _ => None,
                }),
                min_price_cents: query.get("min_price").and_then(|s| s.parse().ok()),
                max_price_cents: query.get("max_price").and_then(|s| s.parse().ok()),
                q: query.get("q").cloned(),
                sort: query
                    .get("sort")
                    .cloned()
                    .unwrap_or_else(|| "id_asc".to_owned()),
                page: query.get("page").and_then(|s| s.parse().ok()).unwrap_or(1),
                limit: query
                    .get("limit")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(24),
            };
            json_result(app.list_products(&filter))
        }
        ("GET", p) if p.starts_with("/api/products/") => {
            let id_str = &p["/api/products/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            let user_id = query
                .get("user_id")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(1);
            match app.get_product(id, user_id) {
                Ok(Some(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(None) => (
                    404,
                    "Not Found",
                    ResponseBody::Json(json!({"error": format!("product {id} not found")})),
                ),
                Err(e) => server_err(e),
            }
        }
        ("POST", "/api/cart/event") => {
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let uid = val
                .get("user_id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            json_result(app.record_cart_event(uid))
        }
        ("POST", "/api/checkout") => {
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let user_id = val
                .get("user_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let Some(arr) = val.get("items").and_then(serde_json::Value::as_array) else {
                return bad_req("missing array field 'items'");
            };
            let mut items = Vec::with_capacity(arr.len());
            for it in arr {
                let (Some(pid), Some(qty)) = (
                    it.get("product_id").and_then(serde_json::Value::as_i64),
                    it.get("qty").and_then(serde_json::Value::as_i64),
                ) else {
                    return bad_req("each item must have integer 'product_id' and 'qty'");
                };
                items.push((pid, qty));
            }
            match app.checkout(user_id, &items) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => (409, "Conflict", ResponseBody::Json(json!({"error": msg}))),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/orders") => {
            let user_id = query
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(20);
            json_result(app.list_orders(user_id, limit))
        }
        ("GET", "/api/analytics") => json_result(app.analytics()),
        ("POST", "/api/sql") => {
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(sql) = val.get("sql").and_then(serde_json::Value::as_str) else {
                return bad_req("missing string field 'sql'");
            };
            match app.run_readonly_sql(sql) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => bad_req(&e.to_string()),
            }
        }
        _ => (
            404,
            "Not Found",
            ResponseBody::Json(json!({"error": format!("unknown route {method} {path}")})),
        ),
    }
}

fn json_result(res: rizzdb::Result<serde_json::Value>) -> (u16, &'static str, ResponseBody) {
    match res {
        Ok(v) => (200, "OK", ResponseBody::Json(v)),
        Err(e) => server_err(e),
    }
}

fn bad_req(msg: &str) -> (u16, &'static str, ResponseBody) {
    (
        400,
        "Bad Request",
        ResponseBody::Json(json!({"error": msg})),
    )
}

fn server_err(e: rizzdb::Error) -> (u16, &'static str, ResponseBody) {
    (
        500,
        "Internal Server Error",
        ResponseBody::Json(json!({"error": e.to_string()})),
    )
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(pct_decode(k), pct_decode(v));
    }
    out
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
