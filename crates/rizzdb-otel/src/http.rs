//! Zero-dependency HTTP/1.1 OTLP/HTTP JSON ingest and GCP Monitoring-style UI server.
//!
//! Exposes standard OTLP/HTTP JSON endpoints (`POST /v1/traces`, `POST /v1/logs`,
//! `POST /v1/metrics`), analytical JSON query endpoints (`/api/otel/*`), Prometheus engine
//! metrics (`GET /metrics`), and an embedded interactive Monitoring UI (`GET /`).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;

use crate::store::{LogFilter, OtelStore, TraceFilter, now_unix_ns};

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 64;

const INDEX_HTML: &str = include_str!("../assets/index.html");

/// Resolves the default frontend assets root (`RIZZDB_ASSETS_DIR`, or `web/dist`).
#[must_use]
pub fn default_assets_dir() -> PathBuf {
    std::env::var_os("RIZZDB_ASSETS_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("web/dist"), PathBuf::from)
}

fn resolve_otel_asset_path(assets_dir: &Path, filename: &str) -> PathBuf {
    let nested = assets_dir.join("otel").join(filename);
    if nested.is_file() {
        return nested;
    }
    let direct = assets_dir.join(filename);
    if direct.is_file() || assets_dir.file_name().is_some_and(|n| n == "otel") {
        return direct;
    }
    nested
}

fn otel_assets_ready(assets_dir: &Path) -> bool {
    resolve_otel_asset_path(assets_dir, "app.js").is_file()
        && resolve_otel_asset_path(assets_dir, "styles.css").is_file()
}

// Runtime UI asset reads live outside deterministic simulation (ADR-0011, ADR-0048).
#[allow(clippy::disallowed_methods)]
fn read_otel_asset(assets_dir: &Path, filename: &str) -> Result<String, PathBuf> {
    let path = resolve_otel_asset_path(assets_dir, filename);
    std::fs::read_to_string(&path).map_err(|_| path)
}

fn missing_assets_html(assets_dir: &Path) -> (u16, &'static str, OtelResponseBody) {
    let dir_display = assets_dir.display();
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\" />\
         <title>RizzDB Observability — Assets Not Built</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:42rem;margin:3rem auto;padding:0 1rem;line-height:1.5\">\
         <h1>RizzDB Observability UI assets not found</h1>\
         <p>Expected compiled frontend bundles under <code>{dir_display}</code> \
         (<code>otel/app.js</code> and <code>otel/styles.css</code>).</p>\
         <p>Build them with <code>(cd web &amp;&amp; npm ci &amp;&amp; npm run build)</code> \
         or point <code>--assets-dir</code> / <code>RIZZDB_ASSETS_DIR</code> to the built assets directory.</p>\
         <p>OTLP ingest (<code>/v1/*</code>), <code>/api/otel/*</code>, and <code>/metrics</code> remain available.</p>\
         </body></html>"
    );
    (
        503,
        "Service Unavailable",
        OtelResponseBody::Text("text/html; charset=utf-8", html),
    )
}

fn missing_asset_text(path: &Path) -> (u16, &'static str, OtelResponseBody) {
    let msg = format!(
        "Frontend asset not found at {}. Build with `(cd web && npm ci && npm run build)` or set --assets-dir / RIZZDB_ASSETS_DIR.\n",
        path.display()
    );
    (
        503,
        "Service Unavailable",
        OtelResponseBody::Text("text/plain; charset=utf-8", msg),
    )
}

/// Rendered HTTP response body returned by [`dispatch_otel_request`].
#[derive(Clone, Debug)]
pub enum OtelResponseBody {
    /// Static UTF-8 asset `(content_type, body)`.
    Static(&'static str, &'static str),
    /// Plain-text or runtime-loaded UTF-8 response (e.g. Prometheus `/metrics`, JS/CSS bundles).
    Text(&'static str, String),
    /// JSON API response.
    Json(serde_json::Value),
}

/// Embedded HTTP/1.1 keep-alive server for standalone `rizzdb-otel` operation.
pub struct OtelHttpServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    retention_thread: Option<JoinHandle<()>>,
}

impl OtelHttpServer {
    /// Binds to `addr` (e.g. `"127.0.0.1:4318"` or `"127.0.0.1:0"`) and starts serving `store`
    /// using [`default_assets_dir`] for compiled frontend bundles.
    ///
    /// If `store.config().retention_secs > 0`, also spawns a low-frequency background retention
    /// sweeper that prunes rows older than the configured TTL.
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    pub fn bind(addr: &str, store: Arc<OtelStore>) -> io::Result<Self> {
        Self::bind_with_assets(addr, store, default_assets_dir())
    }

    /// Binds to `addr` and starts serving `store`, loading compiled Monitoring UI bundles from
    /// `assets_dir` (checking `<assets_dir>/otel/` first, then `<assets_dir>/`).
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    // Network server threads and background TTL sweeper live outside deterministic simulation (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn bind_with_assets(
        addr: &str,
        store: Arc<OtelStore>,
        assets_dir: PathBuf,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let srv_store = Arc::clone(&store);
        let srv_assets = Arc::new(assets_dir);

        let accept_thread = thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                        let st = Arc::clone(&srv_store);
                        let st_stop = Arc::clone(&stop);
                        let assets = Arc::clone(&srv_assets);
                        workers.push(thread::spawn(move || {
                            handle_connection(stream, st, assets, st_stop);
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

        let retention_secs = store.config().retention_secs;
        let retention_thread = if retention_secs > 0 {
            let stop_ret = Arc::clone(&shutdown);
            let ret_store = Arc::clone(&store);
            Some(thread::spawn(move || {
                let sweep_every = Duration::from_secs(60);
                let mut waited = Duration::ZERO;
                while !stop_ret.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(250));
                    waited += Duration::from_millis(250);
                    if waited >= sweep_every {
                        waited = Duration::ZERO;
                        let ttl_ns =
                            i64::try_from(retention_secs).unwrap_or(86_400) * 1_000_000_000;
                        let cutoff = now_unix_ns().saturating_sub(ttl_ns);
                        let _ = ret_store.enforce_retention(cutoff);
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            addr: local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
            retention_thread,
        })
    }

    /// Actual bound socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signals shutdown and joins accept and retention threads.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.retention_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for OtelHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.retention_thread.take() {
            let _ = h.join();
        }
    }
}

/// Dispatches an OTLP ingest, `/api/otel/*`, `/metrics`, or Monitoring UI route against `store`,
/// loading compiled frontend bundles from `assets_dir`.
///
/// Returns `Some((status, reason, body))` if the route belongs to the observability backend, or
/// `None` if unhandled (allowing host apps like `rizzdb-demo-shop` to embed it directly).
#[must_use]
pub fn dispatch_otel_request(
    store: &OtelStore,
    assets_dir: &Path,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &[u8],
) -> Option<(u16, &'static str, OtelResponseBody)> {
    match (method, path) {
        // Standalone UI + embedded /monitoring mount (clean path-based routing)
        ("GET", p)
            if matches!(
                p,
                "/" | "/index.html"
                    | "/traces"
                    | "/logs"
                    | "/metrics-explorer"
                    | "/monitoring"
                    | "/monitoring/"
                    | "/monitoring/overview"
                    | "/monitoring/traces"
                    | "/monitoring/logs"
                    | "/monitoring/metrics"
            ) || p.starts_with("/monitoring/traces/")
                || p.starts_with("/monitoring/logs/")
                || p.starts_with("/traces/")
                || p.starts_with("/logs/") =>
        {
            if otel_assets_ready(assets_dir) {
                Some((
                    200,
                    "OK",
                    OtelResponseBody::Static("text/html; charset=utf-8", INDEX_HTML),
                ))
            } else {
                Some(missing_assets_html(assets_dir))
            }
        }
        ("GET", "/otel.css") | ("GET", "/monitoring/otel.css") => {
            match read_otel_asset(assets_dir, "styles.css") {
                Ok(css) => Some((
                    200,
                    "OK",
                    OtelResponseBody::Text("text/css; charset=utf-8", css),
                )),
                Err(path) => Some(missing_asset_text(&path)),
            }
        }
        ("GET", "/otel.js") | ("GET", "/monitoring/otel.js") => {
            match read_otel_asset(assets_dir, "app.js") {
                Ok(js) => Some((
                    200,
                    "OK",
                    OtelResponseBody::Text("application/javascript; charset=utf-8", js),
                )),
                Err(path) => Some(missing_asset_text(&path)),
            }
        }

        // Standard OTLP/HTTP JSON ingest
        ("POST", "/v1/traces") => Some(handle_ingest(body, |v| store.ingest_traces_json(v))),
        ("POST", "/v1/logs") => Some(handle_ingest(body, |v| store.ingest_logs_json(v))),
        ("POST", "/v1/metrics") => Some(handle_ingest(body, |v| store.ingest_metrics_json(v))),

        // Query / Analytics API
        ("GET", "/api/otel/health") => Some((
            200,
            "OK",
            OtelResponseBody::Json(json!({
                "status": "ok",
                "retention_secs": store.config().retention_secs,
            })),
        )),
        ("GET", "/api/otel/overview") => {
            let window_secs = query
                .get("window_secs")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(3600);
            let service = query.get("service").map(String::as_str);
            Some(json_res(store.overview(window_secs, service)))
        }
        ("GET", "/api/otel/traces") => {
            let filter = TraceFilter {
                service: query.get("service").cloned(),
                query: query.get("q").cloned(),
                status: query.get("status").cloned(),
                min_ms: query.get("min_ms").and_then(|s| s.parse::<f64>().ok()),
                window_secs: query
                    .get("window_secs")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(3600),
                after: query.get("after").cloned(),
                before: query.get("before").cloned(),
                limit: query
                    .get("limit")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(50),
            };
            Some(json_res(store.list_traces(&filter)))
        }
        ("GET", p) if p.starts_with("/api/otel/traces/") => {
            let trace_id = &p["/api/otel/traces/".len()..];
            if trace_id.is_empty() {
                return Some(bad_req("missing trace_id"));
            }
            Some(json_res(store.get_trace(trace_id)))
        }
        ("GET", "/api/otel/logs") => {
            let filter = LogFilter {
                service: query.get("service").cloned(),
                severity: query.get("severity").cloned(),
                trace_id: query.get("trace_id").cloned(),
                query: query.get("q").cloned(),
                window_secs: query
                    .get("window_secs")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(3600),
                after: query.get("after").cloned(),
                before: query.get("before").cloned(),
                limit: query
                    .get("limit")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(100),
            };
            Some(json_res(store.query_logs(&filter)))
        }
        ("GET", "/api/otel/metrics") => {
            let name = query.get("name").map(String::as_str);
            let service = query.get("service").map(String::as_str);
            let window_secs = query
                .get("window_secs")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(3600);
            Some(json_res(store.query_metrics(name, service, window_secs)))
        }
        ("POST", "/api/otel/retention") => {
            let parsed = if body.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice::<serde_json::Value>(body) {
                    Ok(v) => v,
                    Err(e) => return Some(bad_req(&format!("invalid JSON: {e}"))),
                }
            };
            let cutoff_ns = parsed
                .get("cutoff_ns")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_else(|| {
                    let secs = parsed
                        .get("retention_secs")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or_else(|| {
                            i64::try_from(store.config().retention_secs).unwrap_or(86_400)
                        });
                    now_unix_ns().saturating_sub(secs.saturating_mul(1_000_000_000))
                });
            match store.enforce_retention(cutoff_ns) {
                Ok(rep) => Some((
                    200,
                    "OK",
                    OtelResponseBody::Json(json!({
                        "cutoff_ns": rep.cutoff_ns,
                        "deleted_spans": rep.deleted_spans,
                        "deleted_logs": rep.deleted_logs,
                        "deleted_metrics": rep.deleted_metrics,
                    })),
                )),
                Err(e) => Some(server_err(e)),
            }
        }
        ("GET", "/metrics") => Some((
            200,
            "OK",
            OtelResponseBody::Text(
                "text/plain; version=0.0.4; charset=utf-8",
                store.db().metrics().to_prometheus(),
            ),
        )),
        _ => None,
    }
}

fn handle_ingest(
    body: &[u8],
    f: impl FnOnce(&serde_json::Value) -> rizzdb::Result<usize>,
) -> (u16, &'static str, OtelResponseBody) {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return bad_req("invalid OTLP JSON payload");
    };
    match f(&val) {
        Ok(ingested) => (
            200,
            "OK",
            OtelResponseBody::Json(json!({
                "partialSuccess": {},
                "ingested": ingested,
            })),
        ),
        Err(e) => server_err(e),
    }
}

fn json_res(res: rizzdb::Result<serde_json::Value>) -> (u16, &'static str, OtelResponseBody) {
    match res {
        Ok(v) => (200, "OK", OtelResponseBody::Json(v)),
        Err(e) => server_err(e),
    }
}

fn bad_req(msg: &str) -> (u16, &'static str, OtelResponseBody) {
    (
        400,
        "Bad Request",
        OtelResponseBody::Json(json!({ "error": msg })),
    )
}

fn server_err(err: rizzdb::Error) -> (u16, &'static str, OtelResponseBody) {
    (
        500,
        "Internal Server Error",
        OtelResponseBody::Json(json!({ "error": err.to_string() })),
    )
}

fn handle_connection(
    stream: TcpStream,
    store: Arc<OtelStore>,
    assets_dir: Arc<PathBuf>,
    stop: Arc<AtomicBool>,
) {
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
                OtelResponseBody::Json(json!({ "error": "invalid headers" })),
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
        let (status, reason, resp_body) =
            dispatch_otel_request(&store, &assets_dir, &method, path, &query, &body)
                .unwrap_or_else(|| {
                    (
                        404,
                        "Not Found",
                        OtelResponseBody::Json(
                            json!({ "error": format!("unknown route {method} {path}") }),
                        ),
                    )
                });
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
    body: OtelResponseBody,
    close: bool,
) -> io::Result<()> {
    let (ctype, bytes): (&str, Vec<u8>) = match body {
        OtelResponseBody::Static(ct, s) => (ct, s.as_bytes().to_vec()),
        OtelResponseBody::Text(ct, s) => (ct, s.into_bytes()),
        OtelResponseBody::Json(v) => ("application/json", v.to_string().into_bytes()),
    };
    let conn = if close { "close" } else { "keep-alive" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: {conn}\r\n\r\n",
        bytes.len()
    );
    let mut frame = Vec::with_capacity(header.len() + bytes.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&bytes);
    w.write_all(&frame)?;
    w.flush()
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
