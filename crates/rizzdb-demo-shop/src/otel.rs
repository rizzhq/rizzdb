//! Lightweight OpenTelemetry (OTLP/HTTP JSON) tracing & GCP Cloud Logging correlation.
//!
//! Zero extra crate dependencies: uses `std` + `serde_json` to keep binary size and Cloud Run
//! memory footprint minimal while emitting standard W3C `traceparent` headers, structured JSON
//! logs correlated with GCP Cloud Trace, and OTLP/HTTP JSON (`v1/traces`) spans exported
//! synchronously within each API request (Cloud Run throttles CPU after the response).
//!
//! Environment variables:
//! - `OTEL_SERVICE_NAME`: service name in OTLP resource attributes (default: `"rizzdb-demo-shop"`).
//! - `OTEL_EXPORTER_OTLP_ENDPOINT`: base OTLP/HTTP endpoint, e.g.
//!   `"https://telemetry.googleapis.com"` (GCP Cloud Trace) or `"http://127.0.0.1:4318"`.
//!   When unset or empty, OTLP export is disabled (local dev / tests stay silent).
//! - `GCP_PROJECT`: GCP project ID for `logging.googleapis.com/trace` correlation and the
//!   `gcp.project_id` OTLP resource attribute (required by `telemetry.googleapis.com`).
//! - `RIZZDB_JSON_LOGS`: set to `"1"` to force structured JSON request logs on stdout even
//!   without `GCP_PROJECT`.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

static SPAN_COUNTER: AtomicU64 = AtomicU64::new(1);
static EXPORTER: OnceLock<OtelRuntime> = OnceLock::new();

/// W3C Trace Context propagated across an HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceContext {
    /// 32 lowercase hex chars (128-bit trace ID).
    pub trace_id: String,
    /// 16 lowercase hex chars (64-bit span ID for this HTTP server span).
    pub span_id: String,
    /// Optional 16 lowercase hex chars of the incoming parent span ID.
    pub parent_span_id: Option<String>,
    /// W3C trace flags (bit 0 = sampled).
    pub flags: u8,
}

impl TraceContext {
    /// Extracts trace context from incoming `traceparent` or GCP `X-Cloud-Trace-Context` headers,
    /// or generates a fresh root trace context.
    pub fn from_headers(traceparent: Option<&str>, cloud_trace: Option<&str>) -> Self {
        if let Some(tp) = traceparent
            && let Some((trace_id, parent_id, flags)) = parse_traceparent(tp)
        {
            return Self {
                trace_id,
                span_id: gen_span_id(),
                parent_span_id: Some(parent_id),
                flags,
            };
        }
        if let Some(ct) = cloud_trace
            && let Some((trace_id, parent_id, flags)) = parse_cloud_trace_context(ct)
        {
            return Self {
                trace_id,
                span_id: gen_span_id(),
                parent_span_id: parent_id,
                flags,
            };
        }
        Self {
            trace_id: gen_trace_id(),
            span_id: gen_span_id(),
            parent_span_id: None,
            flags: 1,
        }
    }

    /// Formats this span as a W3C `traceparent` header value.
    pub fn to_traceparent(&self) -> String {
        format!("00-{}-{}-{:02x}", self.trace_id, self.span_id, self.flags)
    }
}

/// A single completed RizzDB operation span attached to an HTTP request.
#[derive(Clone, Debug)]
pub struct DbSpan {
    /// Short operation name (`"rizzdb.sql"`, `"rizzdb.facets"`, `"rizzdb.fts"`, `"rizzdb.events"`).
    pub name: String,
    /// Statement / operation description.
    pub statement: String,
    /// Physical scan plan or path (`Bitmap`, `OrderedIndex ...`, `FTS`, ...).
    pub plan: Option<String>,
    /// Execution duration in milliseconds.
    pub ms: f64,
    /// Output rows.
    pub rows: usize,
    /// Storage rows fetched (when available).
    pub rows_fetched: Option<usize>,
    /// Ordered-index entries asked (when available).
    pub ordered_entries_asked: Option<usize>,
}

struct CompletedRequest {
    ctx: TraceContext,
    method: String,
    path: String,
    query_str: String,
    status: u16,
    start_unix_ns: u64,
    end_unix_ns: u64,
    db_spans: Vec<DbSpan>,
}

struct OtelRuntime {
    service_name: String,
    gcp_project: Option<String>,
    json_logs: bool,
    /// Full OTLP traces URL (`.../v1/traces`); `None` disables export.
    traces_url: Option<String>,
    /// Cached GCE metadata-server access token and its refresh deadline.
    token_cache: Mutex<Option<(String, Instant)>>,
    /// Set after the first export failure was reported on stderr (non-JSON-log mode only).
    warned: AtomicBool,
}

/// Outcome of the synchronous OTLP export of one request.
struct ExportOutcome {
    ms: f64,
    error: Option<String>,
}

fn runtime() -> &'static OtelRuntime {
    EXPORTER.get_or_init(|| {
        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "rizzdb-demo-shop".to_owned());
        let gcp_project = std::env::var("GCP_PROJECT")
            .or_else(|_| std::env::var("GOOGLE_CLOUD_PROJECT"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        let json_logs = gcp_project.is_some()
            || std::env::var("RIZZDB_JSON_LOGS")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());

        let traces_url = endpoint.map(|ep| {
            if ep.ends_with("/v1/traces") {
                ep
            } else {
                format!("{ep}/v1/traces")
            }
        });

        OtelRuntime {
            service_name,
            gcp_project,
            json_logs,
            traces_url,
            token_cache: Mutex::new(None),
            warned: AtomicBool::new(false),
        }
    })
}

/// Returns current wall-clock time in Unix nanoseconds.
pub fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Records a completed HTTP API request: exports its OTLP spans (when an endpoint is set) and
/// emits a structured Cloud Logging JSON line (when enabled).
///
/// The export is synchronous and must happen before the response is written: Cloud Run with
/// request-based billing throttles the CPU once a response is sent, so a background exporter
/// never gets to run (its connections time out). Every API request pays the export round-trip;
/// the log line records it as `otel_export.ms`.
#[allow(clippy::too_many_arguments)]
pub fn record_api_request(
    ctx: TraceContext,
    method: &str,
    path: &str,
    query_str: &str,
    status: u16,
    start_unix_ns: u64,
    end_unix_ns: u64,
    response_json: Option<&Value>,
) {
    let rt = runtime();
    if !rt.json_logs && rt.traces_url.is_none() {
        return;
    }
    let db_spans = response_json.map(extract_db_spans).unwrap_or_default();
    let total_ms = (end_unix_ns.saturating_sub(start_unix_ns) as f64) / 1_000_000.0;

    let export = rt.traces_url.as_deref().map(|url| {
        let req = CompletedRequest {
            ctx: ctx.clone(),
            method: method.to_owned(),
            path: path.to_owned(),
            query_str: query_str.to_owned(),
            status,
            start_unix_ns,
            end_unix_ns,
            db_spans: db_spans.clone(),
        };
        let payload = build_otlp_payload(&[req], &rt.service_name, rt.gcp_project.as_deref());
        let t0 = Instant::now();
        let error = post_otlp(url, &payload, &rt.token_cache).err();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if let Some(err) = &error
            && !rt.json_logs
            && !rt.warned.swap(true, Ordering::Relaxed)
        {
            eprintln!("rizzdb-otel: export to {url} failed (suppressing further warnings): {err}");
        }
        ExportOutcome { ms, error }
    });

    if rt.json_logs {
        let mut entry = json!({
            "severity": if status >= 500 { "ERROR" } else if status >= 400 { "WARNING" } else { "INFO" },
            "message": format!("{method} {path} -> {status} ({total_ms:.1} ms)"),
            "httpRequest": {
                "requestMethod": method,
                "requestUrl": if query_str.is_empty() { path.to_owned() } else { format!("{path}?{query_str}") },
                "status": status,
                "latency": format!("{:.6}s", total_ms / 1000.0),
            },
            "rizzdb": {
                "total_ms": (total_ms * 1000.0).round() / 1000.0,
                "query_count": db_spans.len(),
                "queries": db_spans.iter().map(|s| json!({
                    "op": s.name,
                    "ms": (s.ms * 1000.0).round() / 1000.0,
                    "rows": s.rows,
                    "plan": s.plan,
                    "rows_fetched": s.rows_fetched,
                    "ordered_entries_asked": s.ordered_entries_asked,
                })).collect::<Vec<_>>(),
            },
            "logging.googleapis.com/spanId": ctx.span_id,
            "logging.googleapis.com/trace_sampled": (ctx.flags & 1) != 0,
        });
        if let Some(obj) = entry.as_object_mut() {
            if let Some(proj) = &rt.gcp_project {
                obj.insert(
                    "logging.googleapis.com/trace".to_owned(),
                    Value::String(format!("projects/{proj}/traces/{}", ctx.trace_id)),
                );
            }
            if let Some(exp) = &export {
                obj.insert(
                    "otel_export".to_owned(),
                    json!({
                        "ms": (exp.ms * 1000.0).round() / 1000.0,
                        "ok": exp.error.is_none(),
                        "error": exp.error,
                    }),
                );
            }
        }
        println!("{entry}");
    }
}

fn extract_db_spans(v: &Value) -> Vec<DbSpan> {
    let Some(arr) = v.get("queries").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|q| {
            let sql = q.get("sql").and_then(Value::as_str)?.to_owned();
            let ms = q.get("ms").and_then(Value::as_f64).unwrap_or(0.0);
            let rows = q.get("rows").and_then(Value::as_u64).unwrap_or(0) as usize;
            let plan = q.get("plan").and_then(Value::as_str).map(ToOwned::to_owned);
            let rows_fetched = q
                .get("rows_fetched")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let ordered_entries_asked = q
                .get("ordered_entries_asked")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let name = if sql.starts_with("FACETS ") {
                "rizzdb.facets"
            } else if sql.starts_with("FTS ") {
                "rizzdb.fts"
            } else if sql.starts_with("EventStore::") {
                "rizzdb.events"
            } else {
                "rizzdb.sql"
            }
            .to_owned();
            Some(DbSpan {
                name,
                statement: sql,
                plan,
                ms,
                rows,
                rows_fetched,
                ordered_entries_asked,
            })
        })
        .collect()
}

fn build_otlp_payload(
    batch: &[CompletedRequest],
    service_name: &str,
    gcp_project: Option<&str>,
) -> Value {
    let mut spans = Vec::with_capacity(batch.len() * 3);
    for req in batch {
        let mut attrs = vec![
            kv_str("http.request.method", &req.method),
            kv_str("url.path", &req.path),
            kv_int("http.response.status_code", i64::from(req.status)),
            kv_int("rizzdb.query_count", req.db_spans.len() as i64),
        ];
        if !req.query_str.is_empty() {
            attrs.push(kv_str("url.query", &req.query_str));
        }
        let mut root = json!({
            "traceId": req.ctx.trace_id,
            "spanId": req.ctx.span_id,
            "name": format!("{} {}", req.method, req.path),
            "kind": 2, // SPAN_KIND_SERVER
            "startTimeUnixNano": req.start_unix_ns.to_string(),
            "endTimeUnixNano": req.end_unix_ns.to_string(),
            "attributes": attrs,
            "status": { "code": if req.status >= 500 { 2 } else { 1 } },
        });
        if let Some(parent) = &req.ctx.parent_span_id
            && let Some(obj) = root.as_object_mut()
        {
            obj.insert("parentSpanId".to_owned(), Value::String(parent.clone()));
        }
        spans.push(root);

        let mut cursor_ns = req.start_unix_ns;
        for db in &req.db_spans {
            let dur_ns = (db.ms.max(0.0) * 1_000_000.0) as u64;
            let end_ns = cursor_ns.saturating_add(dur_ns).min(req.end_unix_ns);
            let mut db_attrs = vec![
                kv_str("db.system", "rizzdb"),
                kv_str("db.statement", &db.statement),
                kv_int("db.rizzdb.rows_out", db.rows as i64),
                kv_double("db.rizzdb.duration_ms", db.ms),
            ];
            if let Some(plan) = &db.plan {
                db_attrs.push(kv_str("db.rizzdb.plan", plan));
            }
            if let Some(fetched) = db.rows_fetched {
                db_attrs.push(kv_int("db.rizzdb.rows_fetched", fetched as i64));
            }
            if let Some(asked) = db.ordered_entries_asked {
                db_attrs.push(kv_int("db.rizzdb.ordered_entries_asked", asked as i64));
            }
            spans.push(json!({
                "traceId": req.ctx.trace_id,
                "spanId": gen_span_id(),
                "parentSpanId": req.ctx.span_id,
                "name": db.name,
                "kind": 3, // SPAN_KIND_CLIENT
                "startTimeUnixNano": cursor_ns.to_string(),
                "endTimeUnixNano": end_ns.to_string(),
                "attributes": db_attrs,
                "status": { "code": 1 },
            }));
            cursor_ns = end_ns;
        }
    }

    let mut resource_attrs = vec![
        kv_str("service.name", service_name),
        kv_str("telemetry.sdk.name", "rizzdb-otel-lite"),
        kv_str("telemetry.sdk.language", "rust"),
    ];
    // The Telemetry API (`telemetry.googleapis.com`) files spans under this project.
    if let Some(proj) = gcp_project {
        resource_attrs.push(kv_str("gcp.project_id", proj));
    }
    json!({
        "resourceSpans": [{
            "resource": { "attributes": resource_attrs },
            "scopeSpans": [{
                "scope": { "name": "rizzdb-demo-shop", "version": env!("CARGO_PKG_VERSION") },
                "spans": spans,
            }]
        }]
    })
}

fn kv_str(key: &str, val: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": val } })
}

fn kv_int(key: &str, val: i64) -> Value {
    json!({ "key": key, "value": { "intValue": val.to_string() } })
}

fn kv_double(key: &str, val: f64) -> Value {
    json!({ "key": key, "value": { "doubleValue": val } })
}

fn post_otlp(
    url: &str,
    payload: &Value,
    token_cache: &Mutex<Option<(String, Instant)>>,
) -> Result<(), String> {
    let body = payload.to_string();
    if let Some(rest) = url.strip_prefix("http://") {
        let (host_port, path) = rest.split_once('/').unwrap_or((rest, ""));
        let addr = if host_port.contains(':') {
            host_port.to_owned()
        } else {
            format!("{host_port}:80")
        };
        let mut stream = TcpStream::connect(&addr).map_err(|e| format!("connect {addr}: {e}"))?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "POST /{path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        let mut resp = [0u8; 256];
        let n = stream.read(&mut resp).unwrap_or(0);
        let head = String::from_utf8_lossy(&resp[..n]);
        if head.starts_with("HTTP/1.") && (head.contains(" 200 ") || head.contains(" 202 ")) {
            return Ok(());
        }
        return Err(format!(
            "unexpected response: {}",
            head.lines().next().unwrap_or("")
        ));
    }

    // HTTPS endpoint (e.g. GCP `https://telemetry.googleapis.com/v1/traces`): fetch the GCE
    // metadata-server OAuth2 token of the service account when running on Cloud Run / GCE and
    // send via `curl`. No `x-goog-user-project` header: a service account needs no quota
    // project, and the spans carry the `gcp.project_id` resource attribute.
    let bearer = if url.contains("googleapis.com") {
        let mut cache = token_cache.lock().unwrap_or_else(|e| e.into_inner());
        fetch_gcp_token(&mut cache)
    } else {
        None
    };
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--fail-with-body",
        "--max-time",
        "5",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
    ]);
    if let Some(tok) = bearer {
        cmd.arg("-H").arg(format!("Authorization: Bearer {tok}"));
    }
    cmd.arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait curl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        // `--fail-with-body` puts the server's error body (e.g. a Google API error) on stdout.
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let resp: String = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !resp.is_empty() {
            msg.push_str(": ");
            msg.extend(resp.chars().take(500));
        }
        Err(msg)
    }
}

fn fetch_gcp_token(cache: &mut Option<(String, Instant)>) -> Option<String> {
    if let Some((tok, exp)) = cache
        && Instant::now() < *exp
    {
        return Some(tok.clone());
    }
    let mut stream = TcpStream::connect("metadata.google.internal:80").ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = "GET /computeMetadata/v1/instance/service-accounts/default/token HTTP/1.1\r\n\
               Host: metadata.google.internal\r\n\
               Metadata-Flavor: Google\r\n\
               Connection: close\r\n\r\n";
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (_, body) = raw.split_once("\r\n\r\n")?;
    let val: Value = serde_json::from_str(body).ok()?;
    let token = val.get("access_token")?.as_str()?.to_owned();
    let expires_in = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3000);
    let ttl = Duration::from_secs(expires_in.saturating_sub(120).max(60));
    *cache = Some((token.clone(), Instant::now() + ttl));
    Some(token)
}

fn parse_traceparent(header: &str) -> Option<(String, String, u8)> {
    let parts: Vec<&str> = header.trim().split('-').collect();
    if parts.len() < 4 || parts[0].len() != 2 || parts[1].len() != 32 || parts[2].len() != 16 {
        return None;
    }
    if !is_hex(parts[1]) || !is_hex(parts[2]) || parts[1].bytes().all(|b| b == b'0') {
        return None;
    }
    let flags = u8::from_str_radix(parts[3], 16).ok()?;
    Some((
        parts[1].to_ascii_lowercase(),
        parts[2].to_ascii_lowercase(),
        flags,
    ))
}

fn parse_cloud_trace_context(header: &str) -> Option<(String, Option<String>, u8)> {
    // Format: TRACE_ID/SPAN_ID;o=TRACE_TRUE
    let (id_part, opt_part) = header.trim().split_once(';').unwrap_or((header.trim(), ""));
    let (trace_id, span_dec) = id_part.split_once('/').unwrap_or((id_part, ""));
    if trace_id.len() != 32 || !is_hex(trace_id) || trace_id.bytes().all(|b| b == b'0') {
        return None;
    }
    let parent = span_dec
        .parse::<u64>()
        .ok()
        .filter(|&n| n != 0)
        .map(|n| format!("{n:016x}"));
    let flags = if opt_part.contains("o=0") { 0 } else { 1 };
    Some((trace_id.to_ascii_lowercase(), parent, flags))
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn gen_span_id() -> String {
    let seq = SPAN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = now_unix_ns();
    let mixed = mix64(t ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let non_zero = if mixed == 0 { 1 } else { mixed };
    format!("{non_zero:016x}")
}

fn gen_trace_id() -> String {
    let hi = mix64(now_unix_ns() ^ SPAN_COUNTER.fetch_add(1, Ordering::Relaxed));
    let lo = mix64(hi ^ 0xBF58_476D_1CE4_E5B9);
    format!("{:016x}{:016x}", hi | 1, lo | 1)
}

fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_w3c_traceparent_and_cloud_trace_context() {
        let ctx = TraceContext::from_headers(
            Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
            None,
        );
        assert_eq!(ctx.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(ctx.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert_eq!(ctx.flags, 1);
        assert!(
            ctx.to_traceparent()
                .starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-")
        );

        let gcp =
            TraceContext::from_headers(None, Some("105445aa7843bc8bf206b12000100000/123456;o=1"));
        assert_eq!(gcp.trace_id, "105445aa7843bc8bf206b12000100000");
        assert_eq!(gcp.parent_span_id.as_deref(), Some("000000000001e240"));
        assert_eq!(gcp.flags, 1);
    }

    #[test]
    fn builds_and_posts_valid_otlp_http_json_batch() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock otlp");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).expect("read");
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            req
        });

        let req = CompletedRequest {
            ctx: TraceContext::from_headers(None, None),
            method: "GET".to_owned(),
            path: "/api/products".to_owned(),
            query_str: "category=1".to_owned(),
            status: 200,
            start_unix_ns: 1_000_000_000,
            end_unix_ns: 1_015_000_000,
            db_spans: vec![DbSpan {
                name: "rizzdb.sql".to_owned(),
                statement: "SELECT id FROM products LIMIT 24".to_owned(),
                plan: Some("OrderedIndex idx_products_cat_rating".to_owned()),
                ms: 4.2,
                rows: 24,
                rows_fetched: Some(24),
                ordered_entries_asked: Some(25),
            }],
        };
        let payload = build_otlp_payload(&[req], "rizzdb-demo-shop", Some("demo-project"));
        let cache = Mutex::new(None);
        post_otlp(&format!("http://{addr}/v1/traces"), &payload, &cache).expect("post_otlp ok");

        let received = server.join().expect("server join");
        assert!(received.starts_with("POST /v1/traces HTTP/1.1"));
        assert!(received.contains("\"resourceSpans\""));
        assert!(received.contains("\"db.rizzdb.plan\""));
        assert!(received.contains("\"OrderedIndex idx_products_cat_rating\""));
        assert!(received.contains("\"gcp.project_id\""));
        assert!(received.contains("\"demo-project\""));
    }
}
