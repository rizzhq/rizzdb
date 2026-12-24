//! Zero-dependency HTTP/1.1 keep-alive server for the Demo E-shop UI and JSON API.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rizzdb_http::{HttpRequest, HttpResponse, HttpServer, HttpServerConfig};
use serde_json::json;

use crate::shop::{ProductFilter, ShopApp};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Cap unauthenticated OTLP ingest payloads on the public demo container (512 MiB disk budget).
const MAX_PUBLIC_OTLP_BYTES: usize = 128 * 1024;
/// A query past the database's query memory limit (`DatabaseConfig::query_memory_limit`, shared
/// by the running queries) answers 503 with what to do, instead of the instance growing past
/// Cloud Run's memory limit.
fn over_budget_resp(used: usize, budget: usize) -> (u16, &'static str, ResponseBody) {
    (
        503,
        "Service Unavailable",
        ResponseBody::Json(json!({
            "error": format!(
                "The query needs more memory than the demo allows ({} MiB of {} MiB for all \
                 running queries). Narrow it (a WHERE or LIMIT) or try again in a moment.",
                used / (1024 * 1024),
                budget / (1024 * 1024)
            )
        })),
    )
}

/// When this process's server started (Unix ns), set by the first [`DemoHttpServer::bind`]:
/// with the process id it names the instance, so a measurement tells a restart apart.
static STARTED_UNIX_NS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
static OPEN_MS: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

/// Records how long this process took to open (and check) its database, for `GET /api/memory`.
/// The first call wins.
pub fn record_open_ms(ms: f64) {
    OPEN_MS.get_or_init(|| ms);
}

/// `GET /api/memory`: the process's resident memory now and at its peak (`VmRSS`, `VmHWM` of
/// `/proc/self/status`; null where there is none), the instance's id and its open time
/// (`record_open_ms`; null if not recorded). No database work, so a measurement can read it
/// without touching the caches.
#[allow(clippy::disallowed_methods)] // procfs of this process, not database storage (ADR-0011)
fn memory_json() -> serde_json::Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kib = |key: &str| {
        status.lines().find_map(|l| {
            l.strip_prefix(key)?
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse::<u64>()
                .ok()
                .map(|v| v * 1024)
        })
    };
    let started = STARTED_UNIX_NS.get().copied().unwrap_or(0);
    json!({
        "rss_bytes": kib("VmRSS:"),
        "peak_rss_bytes": kib("VmHWM:"),
        "instance": format!("{}-{started}", std::process::id()),
        "open_ms": OPEN_MS.get().copied(),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "cgroup": cgroup_memory(),
    })
}

/// The parts of `memory.stat` reported: cgroup v2's, then v1's.
const STAT_KEYS: [&str; 12] = [
    "anon",
    "file",
    "shmem",
    "file_dirty",
    "kernel",
    "sock",
    "rss",
    "cache",
    "mapped_file",
    "total_rss",
    "total_cache",
    "total_shmem",
];

/// What the container's memory limit counts: the cgroup's usage and its parts (`anon`,
/// `file`, `shmem`, ...) from cgroup v2 (`memory.current`, `memory.peak`, `memory.stat`) or v1
/// (`memory.usage_in_bytes`, `memory.max_usage_in_bytes`, `memory.stat`); null outside a
/// cgroup that exposes them.
#[allow(clippy::disallowed_methods)] // procfs/cgroupfs of this process, not database storage (ADR-0011)
fn cgroup_memory() -> serde_json::Value {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let num = |path: &str| read(path).and_then(|t| t.trim().parse::<u64>().ok());
    let stat = |path: &str| -> serde_json::Map<String, serde_json::Value> {
        read(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (k, v) = l.split_once(' ')?;
                STAT_KEYS
                    .contains(&k)
                    .then(|| (k.to_owned(), json!(v.trim().parse::<u64>().ok())))
            })
            .collect()
    };
    if let Some(current) = num("/sys/fs/cgroup/memory.current") {
        return json!({
            "current": current,
            "peak": num("/sys/fs/cgroup/memory.peak"),
            "max": read("/sys/fs/cgroup/memory.max").map(|t| t.trim().to_owned()),
            "stat": stat("/sys/fs/cgroup/memory.stat"),
        });
    }
    if let Some(current) = num("/sys/fs/cgroup/memory/memory.usage_in_bytes") {
        return json!({
            "current": current,
            "peak": num("/sys/fs/cgroup/memory/memory.max_usage_in_bytes"),
            "max": num("/sys/fs/cgroup/memory/memory.limit_in_bytes").map(|v| v.to_string()),
            "stat": stat("/sys/fs/cgroup/memory/memory.stat"),
        });
    }
    serde_json::Value::Null
}

const INDEX_HTML: &str = include_str!("../assets/index.html");

/// Resolves the default frontend assets root (`RIZZDB_ASSETS_DIR`, or `web/dist`).
#[must_use]
pub fn default_assets_dir() -> PathBuf {
    rizzdb_otel::http::default_assets_dir()
}

pub(crate) fn resolve_shop_asset_path(assets_dir: &Path, filename: &str) -> PathBuf {
    let nested = assets_dir.join("shop").join(filename);
    if nested.is_file() {
        return nested;
    }
    let direct = assets_dir.join(filename);
    if direct.is_file() || assets_dir.file_name().is_some_and(|n| n == "shop") {
        return direct;
    }
    nested
}

fn shop_assets_ready(assets_dir: &Path) -> bool {
    resolve_shop_asset_path(assets_dir, "app.js").is_file()
        && resolve_shop_asset_path(assets_dir, "styles.css").is_file()
}

// Runtime UI asset reads live outside deterministic simulation (ADR-0011, ADR-0048).
#[allow(clippy::disallowed_methods)]
fn read_shop_asset(assets_dir: &Path, filename: &str) -> Result<String, PathBuf> {
    let path = resolve_shop_asset_path(assets_dir, filename);
    std::fs::read_to_string(&path).map_err(|_| path)
}

fn missing_shop_assets_html(assets_dir: &Path) -> (u16, &'static str, ResponseBody) {
    let dir_display = assets_dir.display();
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\" />\
         <title>RizzShop — Assets Not Built</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:42rem;margin:3rem auto;padding:0 1rem;line-height:1.5\">\
         <h1>RizzShop UI assets not found</h1>\
         <p>Expected compiled frontend bundles under <code>{dir_display}</code> \
         (<code>shop/app.js</code> and <code>shop/styles.css</code>).</p>\
         <p>Build them with <code>(cd web &amp;&amp; npm ci &amp;&amp; npm run build)</code> \
         or point <code>--assets-dir</code> / <code>RIZZDB_ASSETS_DIR</code> to the built assets directory.</p>\
         <p>JSON API endpoints (<code>/api/*</code>) remain available.</p>\
         </body></html>"
    );
    (
        503,
        "Service Unavailable",
        ResponseBody::Text("text/html; charset=utf-8", html),
    )
}

fn missing_asset_text(path: &Path) -> (u16, &'static str, ResponseBody) {
    let msg = format!(
        "Frontend asset not found at {}. Build with `(cd web && npm ci && npm run build)` or set --assets-dir / RIZZDB_ASSETS_DIR.\n",
        path.display()
    );
    (
        503,
        "Service Unavailable",
        ResponseBody::Text("text/plain; charset=utf-8", msg),
    )
}

/// Embedded HTTP/1.1 keep-alive server serving the Demo E-shop UI and `/api/*` endpoints.
pub struct DemoHttpServer {
    inner: Option<HttpServer>,
    addr: SocketAddr,
    shutdown: Arc<(Mutex<bool>, Condvar)>,
    retention_thread: Option<JoinHandle<()>>,
    _telemetry_sink: Arc<crate::otel::LocalTelemetrySink>,
}

impl DemoHttpServer {
    /// Binds to `addr` (e.g. `"0.0.0.0:8080"` or `"127.0.0.1:0"`) and starts serving `app`
    /// using [`default_assets_dir`] for compiled frontend bundles.
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    pub fn bind(addr: &str, app: Arc<ShopApp>) -> io::Result<Self> {
        Self::bind_with_assets(addr, app, default_assets_dir())
    }

    /// Binds to `addr` and starts serving `app`, loading compiled frontend bundles from
    /// `assets_dir` (`<assets_dir>/shop/` and `<assets_dir>/otel/`) and reading
    /// `RIZZDB_ADMIN_TOKEN` from the environment for admin write authorization.
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    pub fn bind_with_assets(
        addr: &str,
        app: Arc<ShopApp>,
        assets_dir: PathBuf,
    ) -> io::Result<Self> {
        let admin_token = std::env::var("RIZZDB_ADMIN_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        Self::bind_with_options(addr, app, assets_dir, admin_token)
    }

    /// Binds to `addr` with an explicit admin authorization token (for tests and configured
    /// deployments). When `admin_token` is `None` or empty, admin write routes fail closed (`403`).
    ///
    /// # Errors
    ///
    /// Propagates TCP bind errors.
    // Background TTL sweeper thread lives outside deterministic simulation (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn bind_with_options(
        addr: &str,
        app: Arc<ShopApp>,
        assets_dir: PathBuf,
        admin_token: Option<String>,
    ) -> io::Result<Self> {
        STARTED_UNIX_NS.get_or_init(crate::otel::now_unix_ns);
        let telemetry_sink = Arc::new(crate::otel::LocalTelemetrySink::spawn(Arc::clone(
            app.otel_store(),
        )));
        let sink_for_handler = Arc::clone(&telemetry_sink);
        let srv_app = Arc::clone(&app);
        let srv_assets = Arc::new(assets_dir);
        let srv_admin_token = Arc::new(admin_token.filter(|s| !s.is_empty()));
        let config = HttpServerConfig {
            max_body_bytes: MAX_BODY_BYTES,
            ..HttpServerConfig::default()
        };
        let inner = HttpServer::bind(addr, config, move |req| {
            handle_http_request(
                req,
                &srv_app,
                &sink_for_handler,
                &srv_assets,
                srv_admin_token.as_deref(),
            )
        })?;
        let local_addr = inner.local_addr();
        let shutdown = Arc::new((Mutex::new(false), Condvar::new()));

        // Bound embedded OTel storage growth on the 512 MiB container with a periodic TTL sweep.
        let otel_store = Arc::clone(app.otel_store());
        let retention_secs = otel_store.config().retention_secs;
        let retention_thread = if retention_secs > 0 {
            let stop_ret = Arc::clone(&shutdown);
            Some(thread::spawn(move || {
                let sweep_every = Duration::from_secs(60);
                let (lock, cvar) = &*stop_ret;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, timeout) = cvar
                        .wait_timeout(stopped, sweep_every)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    if timeout.timed_out() {
                        drop(stopped);
                        let ttl_ns =
                            i64::try_from(retention_secs).unwrap_or(86_400) * 1_000_000_000;
                        let cutoff = rizzdb_otel::now_unix_ns().saturating_sub(ttl_ns);
                        let _ = otel_store.enforce_retention(cutoff);
                        stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            inner: Some(inner),
            addr: local_addr,
            shutdown,
            retention_thread,
            _telemetry_sink: telemetry_sink,
        })
    }

    /// Actual bound socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    fn signal_shutdown(&self) {
        let (lock, cvar) = &*self.shutdown;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Signals shutdown and joins the accept thread, retention sweeper, and active workers.
    pub fn shutdown(mut self) {
        self.signal_shutdown();
        if let Some(srv) = self.inner.take() {
            srv.shutdown();
        }
        if let Some(h) = self.retention_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DemoHttpServer {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(srv) = self.inner.take() {
            srv.shutdown();
        }
        if let Some(h) = self.retention_thread.take() {
            let _ = h.join();
        }
    }
}

enum ResponseBody {
    Static(&'static str, &'static str),
    Text(&'static str, String),
    Json(serde_json::Value),
}

fn handle_http_request(
    req: &HttpRequest,
    app: &ShopApp,
    telemetry_sink: &crate::otel::LocalTelemetrySink,
    assets_dir: &Path,
    admin_token: Option<&str>,
) -> HttpResponse {
    let query_str = req.target.split_once('?').map_or("", |(_, qs)| qs);
    let path = req.path.as_str();
    let method = req.method.as_str();
    let is_api = path.starts_with("/api/") && !path.starts_with("/api/otel/");
    let trace_ctx = if is_api {
        Some(crate::otel::TraceContext::from_headers(
            req.header("traceparent"),
            req.header("x-cloud-trace-context"),
        ))
    } else {
        None
    };
    let start_ns = if is_api {
        crate::otel::now_unix_ns()
    } else {
        0
    };
    // Preserve repeated query-key comma joining (e.g. `?brand=A&brand=B` -> `"A,B"`).
    let query = parse_query(query_str);
    if is_api {
        crate::otel::clear_request_traces();
    }
    let (status, reason, resp_body) = dispatch(
        app,
        assets_dir,
        admin_token,
        req,
        method,
        path,
        &query,
        &req.body,
    );
    if let Some(ctx) = trace_ctx.as_ref() {
        let end_ns = crate::otel::now_unix_ns();
        let fallback_traces = crate::otel::take_request_traces();
        let resp_json = match &resp_body {
            ResponseBody::Json(v) => Some(v),
            ResponseBody::Static(_, _) | ResponseBody::Text(_, _) => None,
        };
        let fallback_val;
        let effective_json = match resp_json {
            Some(v) if v.get("queries").is_some() => Some(v),
            _ if !fallback_traces.is_empty() => {
                fallback_val = json!({ "queries": fallback_traces });
                Some(&fallback_val)
            }
            other => other,
        };
        telemetry_sink.record(
            ctx.clone(),
            method,
            path,
            query_str,
            status,
            start_ns,
            end_ns,
            effective_json,
        );
        crate::otel::record_api_request(
            ctx.clone(),
            method,
            path,
            query_str,
            status,
            start_ns,
            end_ns,
            effective_json,
        );
    }
    let mut http_resp = match resp_body {
        ResponseBody::Static(ct, s) => HttpResponse::new(status, reason, ct, s.as_bytes().to_vec()),
        ResponseBody::Text(ct, s) => HttpResponse::text(status, reason, ct, s),
        ResponseBody::Json(v) => HttpResponse::json(status, reason, v.to_string()),
    }
    .with_header("Cache-Control", "no-cache");
    if let Some(tp) = trace_ctx
        .as_ref()
        .map(crate::otel::TraceContext::to_traceparent)
    {
        http_resp = http_resp.with_header("traceparent", tp);
    }
    http_resp
}

fn parse_bool(s: Option<&String>) -> Option<bool> {
    match s.map(String::as_str) {
        Some("true" | "1") => Some(true),
        Some("false" | "0") => Some(false),
        _ => None,
    }
}

fn parse_csv_strings(s: Option<&String>) -> Vec<String> {
    let Some(raw) = s else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_csv_i64(s: Option<&String>) -> Vec<i64> {
    parse_csv_strings(s)
        .into_iter()
        .filter_map(|v| v.parse::<i64>().ok())
        .collect()
}

/// Validates that a tracked `page_path` is a safe same-origin relative path (starts with `'/'`,
/// not `"//"`, no backslashes, whitespace, or ASCII control characters, and `<= 256` bytes),
/// blocking stored `javascript:` / `data:` / protocol-relative URL injection.
pub(crate) fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && path.bytes().all(|b| {
            (0x21..=0x7e).contains(&b) && b != b'"' && b != b'\'' && b != b'<' && b != b'>'
        })
}

/// Returns `path` if it is a safe relative path, or `"/"` otherwise.
pub(crate) fn sanitize_page_path(path: &str) -> &str {
    if is_safe_relative_path(path) {
        path
    } else {
        "/"
    }
}

fn admin_token_authorized(req: &HttpRequest, expected: Option<&str>) -> bool {
    let Some(expected) = expected.filter(|s| !s.is_empty()) else {
        return false;
    };
    let provided = req.header("x-admin-token").or_else(|| {
        req.header("authorization").and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
    });
    let Some(provided) = provided else {
        return false;
    };
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn forbidden_admin() -> (u16, &'static str, ResponseBody) {
    (
        403,
        "Forbidden",
        ResponseBody::Json(json!({
            "error": "admin write endpoint requires authorization (X-Admin-Token or Authorization: Bearer matching RIZZDB_ADMIN_TOKEN)"
        })),
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    app: &ShopApp,
    assets_dir: &Path,
    admin_token: Option<&str>,
    req: &HttpRequest,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &[u8],
) -> (u16, &'static str, ResponseBody) {
    // Protect destructive OTel retention wipe on the public demo behind an explicit admin token.
    if method == "POST"
        && path == "/api/otel/retention"
        && !admin_token_authorized(req, admin_token)
    {
        return forbidden_admin();
    }
    // Bound unauthenticated OTLP ingest payloads to protect the 512 MiB container disk.
    if method == "POST" && path.starts_with("/v1/") && body.len() > MAX_PUBLIC_OTLP_BYTES {
        return (
            413,
            "Payload Too Large",
            ResponseBody::Json(json!({
                "error": format!("OTLP payload exceeds public demo limit ({MAX_PUBLIC_OTLP_BYTES} bytes)")
            })),
        );
    }

    // Embedded OpenTelemetry ingest, Monitoring UI (/monitoring), and Prometheus /metrics.
    let is_otel_route = path == "/monitoring"
        || path.starts_with("/monitoring/")
        || path == "/otel.css"
        || path == "/otel.js"
        || path.starts_with("/api/otel/")
        || path.starts_with("/v1/")
        || path == "/metrics";
    if is_otel_route {
        let otel_assets_dir = assets_dir.join("otel");
        if let Some((status, reason, otel_body)) = rizzdb_otel::dispatch_otel_request(
            app.otel_store(),
            &otel_assets_dir,
            method,
            path,
            query,
            body,
        ) {
            let mapped = match otel_body {
                rizzdb_otel::http::OtelResponseBody::Static(ct, s) => ResponseBody::Static(ct, s),
                rizzdb_otel::http::OtelResponseBody::Text(ct, s) => ResponseBody::Text(ct, s),
                rizzdb_otel::http::OtelResponseBody::Json(v) => ResponseBody::Json(v),
            };
            return (status, reason, mapped);
        }
    }

    match (method, path) {
        ("GET", "/")
        | ("GET", "/index.html")
        | ("GET", "/analytics")
        | ("GET", "/sql")
        | ("GET", "/orders")
        | ("GET", "/admin") => {
            if shop_assets_ready(assets_dir) {
                (
                    200,
                    "OK",
                    ResponseBody::Static("text/html; charset=utf-8", INDEX_HTML),
                )
            } else {
                missing_shop_assets_html(assets_dir)
            }
        }
        ("GET", p) if p.starts_with("/c/") || p.starts_with("/p/") || p.starts_with("/admin/") => {
            if shop_assets_ready(assets_dir) {
                (
                    200,
                    "OK",
                    ResponseBody::Static("text/html; charset=utf-8", INDEX_HTML),
                )
            } else {
                missing_shop_assets_html(assets_dir)
            }
        }
        ("GET", "/styles.css") => match read_shop_asset(assets_dir, "styles.css") {
            Ok(css) => (
                200,
                "OK",
                ResponseBody::Text("text/css; charset=utf-8", css),
            ),
            Err(path) => missing_asset_text(&path),
        },
        ("GET", "/app.js") => match read_shop_asset(assets_dir, "app.js") {
            Ok(js) => (
                200,
                "OK",
                ResponseBody::Text("application/javascript; charset=utf-8", js),
            ),
            Err(path) => missing_asset_text(&path),
        },
        ("GET", "/api/health") => json_result(app.health()),
        ("GET", "/api/memory") => (200, "OK", ResponseBody::Json(memory_json())),
        ("GET", "/api/categories") => json_result(app.categories()),
        ("GET", "/api/suggest") => {
            let q = query.get("q").map_or("", String::as_str);
            let cat = query.get("category").and_then(|s| s.parse().ok());
            json_result(app.suggest(q, cat))
        }
        ("GET", "/api/products") => {
            if query.get("view").map(String::as_str) == Some("table") || query.contains_key("stock")
            {
                let q = query.get("q").map(String::as_str);
                let category_id = query
                    .get("category_id")
                    .or_else(|| query.get("category"))
                    .and_then(|s| s.parse::<i64>().ok());
                let stock = query.get("stock").map(String::as_str);
                let after = query.get("after").map(String::as_str);
                let before = query.get("before").map(String::as_str);
                let limit = query
                    .get("limit")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(25);
                return json_result(app.admin_list_products(
                    q,
                    category_id,
                    stock,
                    after,
                    before,
                    limit,
                ));
            }
            let filter = ProductFilter {
                category_id: query.get("category").and_then(|s| s.parse().ok()),
                brands: parse_csv_strings(query.get("brand")),
                colors: parse_csv_strings(query.get("color")),
                warranties: parse_csv_i64(query.get("warranty")),
                in_stock: parse_bool(query.get("in_stock")),
                min_rating_tenths: query.get("min_rating").and_then(|s| s.parse().ok()),
                min_price_cents: query.get("min_price").and_then(|s| s.parse().ok()),
                max_price_cents: query.get("max_price").and_then(|s| s.parse().ok()),
                attr_s: [
                    parse_csv_strings(query.get("s1")),
                    parse_csv_strings(query.get("s2")),
                    parse_csv_strings(query.get("s3")),
                    parse_csv_strings(query.get("s4")),
                    parse_csv_strings(query.get("s5")),
                    parse_csv_strings(query.get("s6")),
                ],
                attr_n_min: [
                    query.get("min_n1").and_then(|s| s.parse().ok()),
                    query.get("min_n2").and_then(|s| s.parse().ok()),
                ],
                attr_n_max: [
                    query.get("max_n1").and_then(|s| s.parse().ok()),
                    query.get("max_n2").and_then(|s| s.parse().ok()),
                ],
                attr_b: [
                    parse_bool(query.get("b1")),
                    parse_bool(query.get("b2")),
                    parse_bool(query.get("b3")),
                ],
                q: query.get("q").cloned(),
                sort: query
                    .get("sort")
                    .cloned()
                    .unwrap_or_else(|| "featured".to_owned()),
                after: query.get("after").cloned(),
                before: query.get("before").cloned(),
                limit: query
                    .get("limit")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(24),
            };
            json_result(app.list_products(&filter))
        }
        ("GET", p)
            if p.strip_prefix("/api/products/")
                .and_then(|rest| rest.strip_suffix("/reviews"))
                .is_some() =>
        {
            let id_str = p
                .strip_prefix("/api/products/")
                .and_then(|rest| rest.strip_suffix("/reviews"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(20);
            json_result(app.list_product_reviews(id, after, before, limit))
        }
        ("POST", p)
            if p.strip_prefix("/api/products/")
                .and_then(|rest| rest.strip_suffix("/reviews"))
                .is_some() =>
        {
            let id_str = p
                .strip_prefix("/api/products/")
                .and_then(|rest| rest.strip_suffix("/reviews"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let user_id = val
                .get("user_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(42);
            let rating = val
                .get("rating")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let title = val
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let review_body = val
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if title.len() > 200 || review_body.len() > 4096 {
                return bad_req("review title or body exceeds length limit");
            }
            match app.submit_product_review(id, user_id, rating, title, review_body) {
                Ok(Ok(v)) => (201, "Created", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => server_err(e),
            }
        }
        ("GET", p) if p.starts_with("/api/products/") => {
            let id_str = &p["/api/products/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            if query.get("view").map(String::as_str) == Some("manage") {
                return match app.admin_get_product(id) {
                    Ok(Some(v)) => (200, "OK", ResponseBody::Json(v)),
                    Ok(None) => (
                        404,
                        "Not Found",
                        ResponseBody::Json(json!({"error": "product not found"})),
                    ),
                    Err(e) => server_err(e),
                };
            }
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
        ("PATCH", p) if p.starts_with("/api/products/") => {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let id_str = &p["/api/products/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let patch = crate::admin::AdminProductUpdate {
                sku: val.get("sku").and_then(serde_json::Value::as_str),
                name: val.get("name").and_then(serde_json::Value::as_str),
                category_id: val.get("category_id").and_then(serde_json::Value::as_i64),
                brand: val.get("brand").and_then(serde_json::Value::as_str),
                color: val.get("color").and_then(serde_json::Value::as_str),
                warranty_months: val
                    .get("warranty_months")
                    .and_then(serde_json::Value::as_i64),
                price_cents: val.get("price_cents").and_then(serde_json::Value::as_i64),
                tags: val.get("tags").and_then(serde_json::Value::as_str),
                specs: val.get("specs").filter(|v| !v.is_null()),
                stock_delta: val.get("stock_delta").and_then(serde_json::Value::as_i64),
                warehouse_id: val
                    .get("warehouse_id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(1),
                reason: val
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("catalog_edit"),
            };
            if patch.sku.is_some_and(|s| s.len() > 64)
                || patch.name.is_some_and(|s| s.len() > 200)
                || patch.brand.is_some_and(|s| s.len() > 100)
                || patch.color.is_some_and(|s| s.len() > 64)
                || patch.tags.is_some_and(|s| s.len() > 512)
                || patch.reason.len() > 200
                || patch.specs.is_some_and(|v| v.to_string().len() > 8192)
            {
                return bad_req("product update field exceeds length limit");
            }
            match app.admin_update_product(id, &patch) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/cart") => {
            let user_id = query
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(42);
            json_result(app.get_cart(user_id))
        }
        ("POST", "/api/cart/items") => {
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let user_id = val
                .get("user_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(42);
            let Some(product_id) = val.get("product_id").and_then(serde_json::Value::as_i64) else {
                return bad_req("missing integer 'product_id'");
            };
            let Some(qty) = val.get("qty").and_then(serde_json::Value::as_i64) else {
                return bad_req("missing integer 'qty'");
            };
            match app.upsert_cart_item(user_id, product_id, qty) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => (409, "Conflict", ResponseBody::Json(json!({"error": msg}))),
                Err(e) => server_err(e),
            }
        }
        ("DELETE", p) if p.starts_with("/api/cart/items/") => {
            let id_str = &p["/api/cart/items/".len()..];
            let Ok(product_id) = id_str.parse::<i64>() else {
                return bad_req("invalid product id");
            };
            let user_id = query
                .get("user_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(42);
            match app.upsert_cart_item(user_id, product_id, 0) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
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
            let status = query.get("status").map(String::as_str);
            let user_id = query.get("user_id").and_then(|s| s.parse::<i64>().ok());
            let q = query.get("q").map(String::as_str);
            let from_ms = query.get("from_ms").and_then(|s| s.parse::<i64>().ok());
            let to_ms = query.get("to_ms").and_then(|s| s.parse::<i64>().ok());
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            json_result(
                app.admin_list_orders(status, user_id, q, from_ms, to_ms, after, before, limit),
            )
        }
        ("POST", p)
            if p.strip_prefix("/api/orders/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .is_some() =>
        {
            let id_str = p
                .strip_prefix("/api/orders/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid order id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let user_id = val
                .get("user_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(42);
            match app.cancel_order_customer(id, user_id) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => (409, "Conflict", ResponseBody::Json(json!({"error": msg}))),
                Err(e) => server_err(e),
            }
        }
        ("POST", p)
            if p.strip_prefix("/api/orders/")
                .and_then(|s| s.strip_suffix("/transition"))
                .is_some() =>
        {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let id_str = p
                .strip_prefix("/api/orders/")
                .and_then(|s| s.strip_suffix("/transition"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid order id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(to_status) = val.get("to_status").and_then(serde_json::Value::as_str) else {
                return bad_req("missing string 'to_status'");
            };
            let actor = val
                .get("actor")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("admin");
            let note = val
                .get("note")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let warehouse_id = val.get("warehouse_id").and_then(serde_json::Value::as_i64);
            let carrier = val.get("carrier").and_then(serde_json::Value::as_str);
            if to_status.len() > 32
                || actor.len() > 64
                || note.len() > 512
                || carrier.is_some_and(|s| s.len() > 64)
            {
                return bad_req("order transition field exceeds length limit");
            }
            match app.admin_transition_order(id, to_status, actor, note, warehouse_id, carrier) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => (409, "Conflict", ResponseBody::Json(json!({"error": msg}))),
                Err(e) => server_err(e),
            }
        }
        ("GET", p) if p.starts_with("/api/orders/") => {
            let id_str = &p["/api/orders/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid order id");
            };
            match app.get_order_detail(id) {
                Ok(Some(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(None) => (
                    404,
                    "Not Found",
                    ResponseBody::Json(json!({"error": format!("order {id} not found")})),
                ),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/session/customer") => {
            let requested = query.get("user_id").and_then(|s| s.parse::<i64>().ok());
            json_result(app.session_customer(requested))
        }
        ("GET", "/api/dashboard") => {
            let window = query.get("window").map_or("7d", String::as_str);
            let tz_offset_min = query
                .get("tz_offset_min")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            json_result(app.admin_dashboard(window, tz_offset_min))
        }
        ("GET", "/api/customers") => {
            let role = query.get("role").map(String::as_str);
            let status = query.get("status").map(String::as_str);
            let q = query.get("q").map(String::as_str);
            let online = query
                .get("online")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            let event = query.get("event").map(String::as_str);
            let from_ms = query.get("from_ms").and_then(|s| s.parse::<i64>().ok());
            let to_ms = query.get("to_ms").and_then(|s| s.parse::<i64>().ok());
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            json_result(app.admin_list_users(
                role, status, q, online, event, from_ms, to_ms, after, before, limit,
            ))
        }
        ("GET", p) if p.starts_with("/api/customers/") => {
            let id_str = &p["/api/customers/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid customer id");
            };
            match app.admin_customer_detail(id) {
                Ok(Some(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(None) => (
                    404,
                    "Not Found",
                    ResponseBody::Json(json!({"error": "customer not found"})),
                ),
                Err(e) => server_err(e),
            }
        }
        ("PATCH", p) if p.starts_with("/api/customers/") => {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let id_str = &p["/api/customers/".len()..];
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid customer id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let patch = crate::admin::AdminUserUpdate {
                name: val.get("name").and_then(serde_json::Value::as_str),
                email: val.get("email").and_then(serde_json::Value::as_str),
                city: val.get("city").and_then(serde_json::Value::as_str),
                role: val.get("role").and_then(serde_json::Value::as_str),
                status: val.get("status").and_then(serde_json::Value::as_str),
                loyalty_tier: val.get("loyalty_tier").and_then(serde_json::Value::as_str),
                address: val.get("address").and_then(serde_json::Value::as_str),
                country: val.get("country").and_then(serde_json::Value::as_str),
            };
            if patch.name.is_some_and(|s| s.len() > 200)
                || patch.email.is_some_and(|s| s.len() > 254)
                || patch.city.is_some_and(|s| s.len() > 128)
                || patch.role.is_some_and(|s| s.len() > 32)
                || patch.status.is_some_and(|s| s.len() > 32)
                || patch.loyalty_tier.is_some_and(|s| s.len() > 32)
                || patch.address.is_some_and(|s| s.len() > 512)
                || patch.country.is_some_and(|s| s.len() > 64)
            {
                return bad_req("customer update field exceeds length limit");
            }
            match app.admin_update_user(id, &patch) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/inventory") => {
            let wh = query
                .get("warehouse_id")
                .and_then(|s| s.parse::<i64>().ok());
            let low = parse_bool(query.get("low_stock")).unwrap_or(false);
            let q = query.get("q").map(String::as_str);
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            let mov_after = query.get("mov_after").map(String::as_str);
            let mov_before = query.get("mov_before").map(String::as_str);
            let mov_limit = query
                .get("mov_limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            json_result(app.admin_inventory(
                wh, low, q, after, before, limit, mov_after, mov_before, mov_limit,
            ))
        }
        ("POST", "/api/inventory/adjust") => {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(product_id) = val.get("product_id").and_then(serde_json::Value::as_i64) else {
                return bad_req("missing integer 'product_id'");
            };
            let warehouse_id = val
                .get("warehouse_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let Some(delta_qty) = val.get("delta_qty").and_then(serde_json::Value::as_i64) else {
                return bad_req("missing integer 'delta_qty'");
            };
            let reason = val
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("manual_adjustment");
            if reason.len() > 200 {
                return bad_req("inventory adjustment reason exceeds length limit");
            }
            match app.admin_adjust_inventory(product_id, warehouse_id, delta_qty, reason) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => (409, "Conflict", ResponseBody::Json(json!({"error": msg}))),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/shipments") => {
            let status = query.get("status").map(String::as_str);
            let carrier = query.get("carrier").map(String::as_str);
            let wh = query
                .get("warehouse_id")
                .and_then(|s| s.parse::<i64>().ok());
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            json_result(app.admin_list_shipments(status, carrier, wh, after, before, limit))
        }
        ("POST", p)
            if p.strip_prefix("/api/shipments/")
                .and_then(|s| s.strip_suffix("/status"))
                .is_some() =>
        {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let id_str = p
                .strip_prefix("/api/shipments/")
                .and_then(|s| s.strip_suffix("/status"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid shipment id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(status) = val.get("status").and_then(serde_json::Value::as_str) else {
                return bad_req("missing string 'status'");
            };
            let actor = val
                .get("actor")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("logistics");
            let note = val
                .get("note")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if status.len() > 32 || actor.len() > 64 || note.len() > 512 {
                return bad_req("shipment update field exceeds length limit");
            }
            match app.admin_update_shipment(id, status, actor, note) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => server_err(e),
            }
        }
        ("GET", "/api/reviews") => {
            let status = query.get("status").map(String::as_str);
            let min_rating = query.get("min_rating").and_then(|s| s.parse::<i64>().ok());
            let after = query.get("after").map(String::as_str);
            let before = query.get("before").map(String::as_str);
            let limit = query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            json_result(app.admin_list_reviews(status, min_rating, after, before, limit))
        }
        ("POST", p)
            if p.strip_prefix("/api/reviews/")
                .and_then(|s| s.strip_suffix("/moderate"))
                .is_some() =>
        {
            if !admin_token_authorized(req, admin_token) {
                return forbidden_admin();
            }
            let id_str = p
                .strip_prefix("/api/reviews/")
                .and_then(|s| s.strip_suffix("/moderate"))
                .unwrap_or("");
            let Ok(id) = id_str.parse::<i64>() else {
                return bad_req("invalid review id");
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(status) = val.get("status").and_then(serde_json::Value::as_str) else {
                return bad_req("missing string 'status'");
            };
            if status.len() > 32 {
                return bad_req("review status exceeds length limit");
            }
            match app.admin_moderate_review(id, status) {
                Ok(Ok(v)) => (200, "OK", ResponseBody::Json(v)),
                Ok(Err(msg)) => bad_req(&msg),
                Err(e) => server_err(e),
            }
        }
        ("POST", "/api/events/track") => {
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
                return bad_req("invalid JSON");
            };
            let Some(event_type) = val.get("event_type").and_then(serde_json::Value::as_str) else {
                return bad_req("missing string 'event_type'");
            };
            let session_id = val
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("anon");
            let user_id = val
                .get("user_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(42);
            let page_path = val
                .get("page_path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("/")
                .trim();
            let category_id = val
                .get("category_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let product_id = val
                .get("product_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let order_id = val
                .get("order_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let detail_json = val
                .get("detail")
                .map(ToString::to_string)
                .unwrap_or_else(|| "{}".to_owned());
            if event_type.len() > 64
                || session_id.len() > 128
                || page_path.len() > 256
                || detail_json.len() > 4096
            {
                return bad_req("event payload exceeds length limit");
            }
            if !is_safe_relative_path(page_path) {
                return bad_req(
                    "invalid page_path: must be a safe relative path starting with '/'",
                );
            }
            json_result(app.track_product_event(
                session_id,
                user_id,
                event_type,
                page_path,
                category_id,
                product_id,
                order_id,
                &detail_json,
            ))
        }
        ("GET", "/api/analytics/overview") => json_result(app.admin_overview()),
        ("GET", "/api/analytics/products") => json_result(app.admin_product_analytics()),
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
                Err(rizzdb::Error::MemoryBudgetExceeded { used, budget }) => {
                    over_budget_resp(used, budget)
                }
                Err(rizzdb::Error::QueryCancelled { reason }) => (
                    408,
                    "Request Timeout",
                    ResponseBody::Json(json!({
                        "error": format!("SQL playground query cancelled: {reason}")
                    })),
                ),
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
        Err(rizzdb::Error::MemoryBudgetExceeded { used, budget }) => over_budget_resp(used, budget),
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
        let key = rizzdb_http::percent_decode(k);
        let val = rizzdb_http::percent_decode(v);
        out.entry(key)
            .and_modify(|existing: &mut String| {
                if !existing.is_empty() && !val.is_empty() {
                    existing.push(',');
                }
                existing.push_str(&val);
            })
            .or_insert(val);
    }
    out
}
