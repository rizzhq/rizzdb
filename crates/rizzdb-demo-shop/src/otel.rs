//! Lightweight OpenTelemetry (OTLP/HTTP JSON) tracing & GCP Cloud Logging correlation.
//!
//! No OpenTelemetry SDK: `serde_json` builds the payload and `ureq` (rustls, keep-alive) sends
//! it, keeping binary size and Cloud Run memory footprint small. Emits standard W3C `traceparent`
//! headers, structured JSON logs correlated with GCP Cloud Trace, and OTLP/HTTP JSON
//! (`v1/traces`) spans sent in batches by a background thread (which needs the CPU between
//! requests: Cloud Run instance-based billing).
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

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::thread;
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
    /// Wall-clock start (Unix nanoseconds), when the shop recorded it.
    pub start_unix_ns: Option<u64>,
    /// Phase 67: the operation's profile phases `(name, exclusive ms, calls)`, longest first.
    pub phases: Vec<(String, f64, u64)>,
    /// Phase 67: the operation's non-zero profile counters.
    pub counters: Vec<(String, u64)>,
}

/// An operation at least this long gets a child span per profile phase (Phase 67); a shorter
/// one carries its phases as attributes only.
const PHASE_SPANS_MIN_MS: f64 = 50.0;
/// A phase shorter than this gets no child span.
const PHASE_SPAN_MIN_MS: f64 = 1.0;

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
    gcp_project: Option<String>,
    json_logs: bool,
    /// Queue to the background exporter; `None` disables export.
    tx: Option<SyncSender<CompletedRequest>>,
}

/// Where an export's time went (reported with a failed export).
#[derive(Default)]
struct ExportPhases {
    /// Getting the metadata-server token (near 0 while cached).
    token_ms: f64,
    /// The POST until the response body is read, both attempts included.
    http_ms: f64,
    /// The first attempt failed on transport (e.g. a stale pooled connection) and was retried.
    retried: bool,
}

/// Requests queued for export at most; when the exporter falls behind, newer spans are dropped.
const QUEUE_CAPACITY: usize = 1024;
/// Requests sent in one OTLP batch at most.
const MAX_BATCH: usize = 64;
/// A failed export is reported at most this often (the others are counted).
const FAILURE_REPORT_INTERVAL: Duration = Duration::from_secs(60);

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

        let tx = endpoint.and_then(|ep| {
            let (url, logs_url, metrics_url) = if ep.ends_with("/v1/traces") {
                let base = ep.trim_end_matches("/v1/traces");
                let is_gcp = base.contains("googleapis.com");
                (
                    ep.clone(),
                    (!is_gcp).then(|| format!("{base}/v1/logs")),
                    (!is_gcp).then(|| format!("{base}/v1/metrics")),
                )
            } else {
                let is_gcp = ep.contains("googleapis.com");
                (
                    format!("{ep}/v1/traces"),
                    (!is_gcp).then(|| format!("{ep}/v1/logs")),
                    (!is_gcp).then(|| format!("{ep}/v1/metrics")),
                )
            };
            let (tx, rx) = mpsc::sync_channel::<CompletedRequest>(QUEUE_CAPACITY);
            let exporter = Exporter {
                url,
                logs_url,
                metrics_url,
                service_name,
                gcp_project: gcp_project.clone(),
                json_logs,
                agent: http_agent(),
                token_cache: Mutex::new(None),
            };
            thread::Builder::new()
                .name("rizzdb-otel-exporter".to_owned())
                .spawn(move || exporter.run(&rx))
                .ok()
                .map(|_| tx)
        });

        OtelRuntime {
            gcp_project,
            json_logs,
            tx,
        }
    })
}

/// Background OTLP exporter: sends queued requests in batches over one keep-alive connection.
///
/// It needs the CPU after the response is written, so on Cloud Run the service runs with
/// instance-based billing (`--no-cpu-throttling`); with request-based billing the CPU is throttled
/// between requests and the export times out (docs/deploy-demo-shop.md, "Observability").
struct Exporter {
    url: String,
    logs_url: Option<String>,
    metrics_url: Option<String>,
    service_name: String,
    gcp_project: Option<String>,
    json_logs: bool,
    agent: ureq::Agent,
    token_cache: Mutex<Option<(String, Instant)>>,
}

impl Exporter {
    fn run(&self, rx: &Receiver<CompletedRequest>) {
        let mut batch = Vec::with_capacity(MAX_BATCH);
        let mut last_report: Option<Instant> = None;
        let mut unreported = 0u64;
        // Ends when every sender is gone (never, for the process-wide runtime).
        while let Ok(first) = rx.recv() {
            batch.push(first);
            while batch.len() < MAX_BATCH {
                match rx.try_recv() {
                    Ok(more) => batch.push(more),
                    Err(_) => break,
                }
            }
            let payload =
                build_otlp_payload(&batch, &self.service_name, self.gcp_project.as_deref());
            let mut phases = ExportPhases::default();
            let result = post_otlp(
                &self.agent,
                &self.url,
                &payload,
                &self.token_cache,
                &mut phases,
            );
            if let Err(err) = result {
                unreported += 1;
                if last_report.is_none_or(|t| t.elapsed() >= FAILURE_REPORT_INTERVAL) {
                    self.report_failure(&err, &phases, batch.len(), unreported);
                    last_report = Some(Instant::now());
                    unreported = 0;
                }
            } else {
                if let Some(logs_url) = &self.logs_url {
                    let logs_payload = build_otlp_logs_payload(&batch, &self.service_name);
                    let mut p = ExportPhases::default();
                    let _ = post_otlp(
                        &self.agent,
                        logs_url,
                        &logs_payload,
                        &self.token_cache,
                        &mut p,
                    );
                }
                if let Some(metrics_url) = &self.metrics_url {
                    let metrics_payload =
                        build_otlp_metrics_payload(&batch, &self.service_name, None, None);
                    let mut p = ExportPhases::default();
                    let _ = post_otlp(
                        &self.agent,
                        metrics_url,
                        &metrics_payload,
                        &self.token_cache,
                        &mut p,
                    );
                }
            }
            batch.clear();
        }
    }

    fn report_failure(&self, err: &str, phases: &ExportPhases, requests: usize, failures: u64) {
        if self.json_logs {
            let entry = json!({
                "severity": "WARNING",
                "message": format!("rizzdb-otel: export to {} failed: {err}", self.url),
                "otel_export": {
                    "error": err,
                    "requests": requests,
                    "failures_since_last_report": failures,
                    "token_ms": (phases.token_ms * 1000.0).round() / 1000.0,
                    "http_ms": (phases.http_ms * 1000.0).round() / 1000.0,
                    "retried": phases.retried,
                },
            });
            println!("{entry}");
        } else {
            eprintln!(
                "rizzdb-otel: export to {} failed ({failures} failure(s) since the last report): {err}",
                self.url
            );
        }
    }
}

/// Returns current wall-clock time in Unix nanoseconds.
pub fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Wall-clock time (Unix nanoseconds) of the monotonic instant `t`, which lies in the past.
pub fn unix_ns_at(t: Instant) -> u64 {
    let ago = u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX);
    now_unix_ns().saturating_sub(ago)
}

thread_local! {
    static REQUEST_TRACES: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Clears any per-request DB query traces accumulated on the current HTTP worker thread.
pub fn clear_request_traces() {
    REQUEST_TRACES.with(|t| t.borrow_mut().clear());
}

/// Appends one serialized `QueryTrace` JSON object to the current HTTP worker thread's buffer so
/// OTel still records DB spans when an API handler returns an error (such as HTTP 503/400).
pub fn push_request_trace(trace_json: Value) {
    REQUEST_TRACES.with(|t| t.borrow_mut().push(trace_json));
}

/// Drains the serialized `QueryTrace` objects recorded on the current HTTP worker thread.
pub fn take_request_traces() -> Vec<Value> {
    REQUEST_TRACES.with(|t| std::mem::take(&mut *t.borrow_mut()))
}

/// Records a completed HTTP API request: emits a structured Cloud Logging JSON line (when enabled)
/// and queues its OTLP spans for the background exporter (non-blocking, bounded).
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
    if !rt.json_logs && rt.tx.is_none() {
        return;
    }
    let db_spans = response_json.map(extract_db_spans).unwrap_or_default();
    let total_ms = (end_unix_ns.saturating_sub(start_unix_ns) as f64) / 1_000_000.0;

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
        if let Some(proj) = &rt.gcp_project
            && let Some(obj) = entry.as_object_mut()
        {
            obj.insert(
                "logging.googleapis.com/trace".to_owned(),
                Value::String(format!("projects/{proj}/traces/{}", ctx.trace_id)),
            );
        }
        println!("{entry}");
    }

    if let Some(tx) = &rt.tx {
        // A full queue drops the spans rather than block the request.
        let _ = tx.try_send(CompletedRequest {
            ctx,
            method: method.to_owned(),
            path: path.to_owned(),
            query_str: query_str.to_owned(),
            status,
            start_unix_ns,
            end_unix_ns,
            db_spans,
        });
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
            let start_unix_ns = q
                .get("start_unix_ns")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok());
            let profile = q.get("profile");
            let phases = profile
                .and_then(|p| p.get("phases"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|e| {
                            Some((
                                e.get(0)?.as_str()?.to_owned(),
                                e.get(1)?.as_f64()?,
                                e.get(2)?.as_u64()?,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let counters = profile
                .and_then(|p| p.get("counters"))
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?)))
                        .collect()
                })
                .unwrap_or_default();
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
                start_unix_ns,
                phases,
                counters,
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

        // Operations without a recorded start are laid out one after another from the request
        // start (their durations are exact, their positions approximate).
        let mut cursor_ns = req.start_unix_ns;
        for db in &req.db_spans {
            let dur_ns = (db.ms.max(0.0) * 1_000_000.0) as u64;
            let start_ns = db
                .start_unix_ns
                .map_or(cursor_ns, |s| s.clamp(req.start_unix_ns, req.end_unix_ns));
            let end_ns = start_ns.saturating_add(dur_ns).min(req.end_unix_ns);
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
            for (name, n) in &db.counters {
                let n = i64::try_from(*n).unwrap_or(i64::MAX);
                db_attrs.push(kv_int(&format!("db.rizzdb.count.{name}"), n));
            }
            for (name, ms, _) in &db.phases {
                db_attrs.push(kv_double(&format!("db.rizzdb.phase_ms.{name}"), *ms));
            }
            let db_span_id = gen_span_id();
            // Phase 67: a slow operation's phases as child spans, longest first, one after
            // another from its start: a phase's time is the sum of its calls, so the spans show
            // where the time went, not when.
            if db.ms >= PHASE_SPANS_MIN_MS {
                let mut phase_start = start_ns;
                for (name, ms, calls) in &db.phases {
                    if *ms < PHASE_SPAN_MIN_MS {
                        continue;
                    }
                    let phase_end = phase_start
                        .saturating_add((ms * 1_000_000.0) as u64)
                        .min(end_ns);
                    spans.push(json!({
                        "traceId": req.ctx.trace_id,
                        "spanId": gen_span_id(),
                        "parentSpanId": db_span_id,
                        "name": format!("rizzdb.phase.{name}"),
                        "kind": 1, // SPAN_KIND_INTERNAL
                        "startTimeUnixNano": phase_start.to_string(),
                        "endTimeUnixNano": phase_end.to_string(),
                        "attributes": [
                            kv_double("db.rizzdb.phase.exclusive_ms", *ms),
                            kv_int("db.rizzdb.phase.calls", i64::try_from(*calls).unwrap_or(i64::MAX)),
                            kv_str("db.rizzdb.phase.layout", "aggregated"),
                        ],
                        "status": { "code": 1 },
                    }));
                    phase_start = phase_end;
                }
            }
            spans.push(json!({
                "traceId": req.ctx.trace_id,
                "spanId": db_span_id,
                "parentSpanId": req.ctx.span_id,
                "name": db.name,
                "kind": 3, // SPAN_KIND_CLIENT
                "startTimeUnixNano": start_ns.to_string(),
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

fn build_otlp_logs_payload(batch: &[CompletedRequest], service_name: &str) -> Value {
    let mut records = Vec::with_capacity(batch.len());
    for req in batch {
        let total_ms = (req.end_unix_ns.saturating_sub(req.start_unix_ns) as f64) / 1_000_000.0;
        let (sev_num, sev_text) = if req.status >= 500 {
            (17, "ERROR")
        } else if req.status >= 400 {
            (13, "WARN")
        } else {
            (9, "INFO")
        };
        let url_str = if req.query_str.is_empty() {
            req.path.clone()
        } else {
            format!("{}?{}", req.path, req.query_str)
        };
        records.push(json!({
            "timeUnixNano": req.end_unix_ns.to_string(),
            "severityNumber": sev_num,
            "severityText": sev_text,
            "traceId": req.ctx.trace_id,
            "spanId": req.ctx.span_id,
            "body": { "stringValue": format!("{} {} -> {} ({total_ms:.2} ms)", req.method, url_str, req.status) },
            "attributes": [
                kv_str("http.request.method", &req.method),
                kv_str("url.path", &req.path),
                kv_int("http.response.status_code", i64::from(req.status)),
                kv_double("rizzdb.total_ms", (total_ms * 1000.0).round() / 1000.0),
                kv_int("rizzdb.query_count", req.db_spans.len() as i64),
            ],
        }));
    }
    json!({
        "resourceLogs": [{
            "resource": { "attributes": [kv_str("service.name", service_name)] },
            "scopeLogs": [{
                "scope": { "name": "rizzdb-demo-shop", "version": env!("CARGO_PKG_VERSION") },
                "logRecords": records,
            }]
        }]
    })
}

fn build_otlp_metrics_payload(
    batch: &[CompletedRequest],
    service_name: &str,
    db_metrics: Option<&rizzdb::DatabaseMetrics>,
    sys_metrics: Option<&rizzdb_otel::SystemSnapshot>,
) -> Value {
    let now_ns = batch
        .last()
        .map_or_else(now_unix_ns, |r| r.end_unix_ns)
        .to_string();
    let mut http_sum = 0.0_f64;
    let mut http_min = f64::INFINITY;
    let mut http_max = 0.0_f64;
    let mut db_sum = 0.0_f64;
    let mut db_count = 0usize;
    let mut db_min = f64::INFINITY;
    let mut db_max = 0.0_f64;

    for req in batch {
        let ms = (req.end_unix_ns.saturating_sub(req.start_unix_ns) as f64) / 1_000_000.0;
        http_sum += ms;
        http_min = http_min.min(ms);
        http_max = http_max.max(ms);
        for d in &req.db_spans {
            db_sum += d.ms;
            db_count += 1;
            db_min = db_min.min(d.ms);
            db_max = db_max.max(d.ms);
        }
    }

    let mut metrics = vec![
        json!({
            "name": "http.server.requests",
            "unit": "1",
            "sum": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asInt": batch.len().to_string(),
                }]
            }
        }),
        json!({
            "name": "http.server.duration",
            "unit": "ms",
            "histogram": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "count": batch.len().to_string(),
                    "sum": http_sum,
                    "min": if http_min.is_finite() { http_min } else { 0.0 },
                    "max": http_max,
                }]
            }
        }),
    ];

    if db_count > 0 {
        metrics.push(json!({
            "name": "rizzdb.query.duration",
            "unit": "ms",
            "histogram": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "count": db_count.to_string(),
                    "sum": db_sum,
                    "min": if db_min.is_finite() { db_min } else { 0.0 },
                    "max": db_max,
                }]
            }
        }));
    }

    if let Some(m) = db_metrics {
        let bc = &m.engine.block_cache;
        let total = bc.hits + bc.misses;
        let hit_pct = if total == 0 {
            100.0
        } else {
            (bc.hits as f64 / total as f64) * 100.0
        };
        metrics.push(json!({
            "name": "rizzdb.wal.retained_bytes",
            "unit": "By",
            "gauge": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asInt": m.engine.wal_retained_bytes.to_string(),
                }]
            }
        }));
        metrics.push(json!({
            "name": "rizzdb.gc.passes",
            "unit": "1",
            "sum": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asInt": m.engine.retention.gc_passes.to_string(),
                }]
            }
        }));
        metrics.push(json!({
            "name": "rizzdb.cache.hit_ratio",
            "unit": "%",
            "gauge": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asDouble": (hit_pct * 100.0).round() / 100.0,
                }]
            }
        }));
        metrics.push(json!({
            "name": "rizzdb.query_memory.used_bytes",
            "unit": "By",
            "gauge": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asInt": m.query_memory_used_bytes.to_string(),
                }]
            }
        }));
        metrics.push(json!({
            "name": "rizzdb.lsm.stalls",
            "unit": "1",
            "sum": {
                "dataPoints": [{
                    "timeUnixNano": now_ns,
                    "asInt": m.engine.lsm.stalls.to_string(),
                }]
            }
        }));
    }

    if let Some(sys) = sys_metrics {
        if let Some(cpu) = sys.cpu_utilization_pct {
            metrics.push(json!({
                "name": "system.cpu.utilization",
                "unit": "%",
                "gauge": {
                    "dataPoints": [{
                        "timeUnixNano": now_ns,
                        "asDouble": (cpu * 100.0).round() / 100.0,
                    }]
                }
            }));
        }
        if let Some(mem) = sys.memory_utilization_pct {
            metrics.push(json!({
                "name": "system.memory.utilization",
                "unit": "%",
                "gauge": {
                    "dataPoints": [{
                        "timeUnixNano": now_ns,
                        "asDouble": (mem * 100.0).round() / 100.0,
                    }]
                }
            }));
        }
    }

    json!({
        "resourceMetrics": [{
            "resource": { "attributes": [kv_str("service.name", service_name)] },
            "scopeMetrics": [{
                "scope": { "name": "rizzdb-demo-shop", "version": env!("CARGO_PKG_VERSION") },
                "metrics": metrics,
            }]
        }]
    })
}

/// Asynchronous non-blocking sink writing demo-shop traces, logs, and metrics into the embedded
/// [`rizzdb_otel::OtelStore`] without adding latency to storefront HTTP responses.
pub struct LocalTelemetrySink {
    tx: Option<SyncSender<CompletedRequest>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl LocalTelemetrySink {
    /// Spawns a bounded background telemetry ingestion worker writing into `store`.
    pub fn spawn(store: std::sync::Arc<rizzdb_otel::OtelStore>) -> Self {
        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "rizzdb-demo-shop".to_owned());
        let (tx, rx) = mpsc::sync_channel::<CompletedRequest>(QUEUE_CAPACITY);
        let worker = thread::Builder::new()
            .name("rizzdb-local-otel".to_owned())
            .spawn(move || {
                let mut batch = Vec::with_capacity(MAX_BATCH);
                while let Ok(first) = rx.recv() {
                    batch.push(first);
                    while batch.len() < MAX_BATCH {
                        match rx.try_recv() {
                            Ok(more) => batch.push(more),
                            Err(_) => break,
                        }
                    }
                    let traces = build_otlp_payload(&batch, &service_name, None);
                    let logs = build_otlp_logs_payload(&batch, &service_name);
                    let db_m = store.db().metrics();
                    let sys_m = store.system_snapshot();
                    let metrics = build_otlp_metrics_payload(
                        &batch,
                        &service_name,
                        Some(&db_m),
                        Some(&sys_m),
                    );
                    let _ = store.ingest_traces_json(&traces);
                    let _ = store.ingest_logs_json(&logs);
                    let _ = store.ingest_metrics_json(&metrics);
                    batch.clear();
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            worker,
        }
    }

    /// Queues one completed API request for local observability storage (drops if full).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        ctx: TraceContext,
        method: &str,
        path: &str,
        query_str: &str,
        status: u16,
        start_unix_ns: u64,
        end_unix_ns: u64,
        response_json: Option<&Value>,
    ) {
        let Some(tx) = &self.tx else {
            return;
        };
        let db_spans = response_json.map(extract_db_spans).unwrap_or_default();
        let _ = tx.try_send(CompletedRequest {
            ctx,
            method: method.to_owned(),
            path: path.to_owned(),
            query_str: query_str.to_owned(),
            status,
            start_unix_ns,
            end_unix_ns,
            db_spans,
        });
    }
}

impl Drop for LocalTelemetrySink {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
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

/// HTTP client for the exporter: rustls TLS, keep-alive connection pool, short timeouts (the
/// export runs inside the request, so a slow collector must not stall the shop for long).
fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .timeout_connect(Some(Duration::from_secs(2)))
        // Keep the TLS connection to the collector across requests that come a while apart.
        .max_idle_age(Duration::from_secs(60))
        .http_status_as_error(false)
        .build()
        .into()
}

/// POSTs one OTLP/HTTP JSON payload. For `*.googleapis.com` it authenticates with the service
/// account's token from the GCE metadata server (Cloud Run / GCE). No `x-goog-user-project`
/// header: a service account needs no quota project, and the spans carry `gcp.project_id`.
fn post_otlp(
    agent: &ureq::Agent,
    url: &str,
    payload: &Value,
    token_cache: &Mutex<Option<(String, Instant)>>,
    phases: &mut ExportPhases,
) -> Result<(), String> {
    let t_token = Instant::now();
    let bearer = if url.contains("googleapis.com") {
        let mut cache = token_cache.lock().unwrap_or_else(|e| e.into_inner());
        let tok = fetch_gcp_token(agent, &mut cache);
        phases.token_ms = t_token.elapsed().as_secs_f64() * 1000.0;
        Some(tok?)
    } else {
        None
    };
    let t_http = Instant::now();
    let body = payload.to_string();
    let send = || {
        let mut req = agent.post(url).header("Content-Type", "application/json");
        if let Some(tok) = &bearer {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        req.send(body.as_str())
    };
    // A pooled keep-alive connection may have been closed by the server while the instance was
    // idle; retry a transport error once on a fresh connection (a duplicate span is harmless).
    let mut resp = match send() {
        Ok(resp) => resp,
        Err(_) => {
            phases.retried = true;
            let r = send();
            phases.http_ms = t_http.elapsed().as_secs_f64() * 1000.0;
            r.map_err(|e| format!("POST {url}: {e}"))?
        }
    };
    let status = resp.status().as_u16();
    // Always read the body to its end: only then does ureq return the connection to the pool
    // (an unread body closes it, and every export would pay a new TLS handshake).
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    phases.http_ms = t_http.elapsed().as_secs_f64() * 1000.0;
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().take(500).collect();
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {text}"));
    }
    // OTLP partial success: HTTP 200 with `partialSuccess.rejectedSpans > 0` means some spans
    // were dropped (the body is `{}` when all were accepted).
    if let Ok(v) = serde_json::from_str::<Value>(&text)
        && let Some(ps) = v.get("partialSuccess")
    {
        let rejected = match ps.get("rejectedSpans") {
            Some(Value::String(n)) => n.parse::<u64>().unwrap_or(0),
            Some(n) => n.as_u64().unwrap_or(0),
            None => 0,
        };
        if rejected > 0 {
            return Err(format!(
                "partial success, {rejected} spans rejected: {text}"
            ));
        }
    }
    Ok(())
}

fn fetch_gcp_token(
    agent: &ureq::Agent,
    cache: &mut Option<(String, Instant)>,
) -> Result<String, String> {
    if let Some((tok, exp)) = cache
        && Instant::now() < *exp
    {
        return Ok(tok.clone());
    }
    let raw = agent
        .get("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token")
        .header("Metadata-Flavor", "Google")
        .call()
        .and_then(|mut r| {
            let status = r.status().as_u16();
            r.body_mut().read_to_string().map(|b| (status, b))
        })
        .map_err(|e| format!("metadata token: {e}"))?;
    let (status, body) = raw;
    if status != 200 {
        return Err(format!("metadata token: HTTP {status}"));
    }
    let val: Value =
        serde_json::from_str(&body).map_err(|e| format!("metadata token: bad JSON: {e}"))?;
    let token = val
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("metadata token: no access_token")?
        .to_owned();
    let expires_in = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3000);
    let ttl = Duration::from_secs(expires_in.saturating_sub(120).max(60));
    *cache = Some((token.clone(), Instant::now() + ttl));
    Ok(token)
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
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Reads one HTTP/1.1 request (headers + `Content-Length` body) from `sock`.
    fn read_http_request(sock: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = sock.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if body.len() >= len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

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
            let req = read_http_request(&mut sock);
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
                start_unix_ns: Some(1_004_000_000),
                phases: vec![("ordered_read".to_owned(), 3.5, 1)],
                counters: vec![("ordered_entries".to_owned(), 25)],
            }],
        };
        let payload = build_otlp_payload(&[req], "rizzdb-demo-shop", Some("demo-project"));
        let spans = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"];
        assert_eq!(
            spans[1]["startTimeUnixNano"], "1004000000",
            "recorded start is kept"
        );
        assert_eq!(spans[1]["endTimeUnixNano"], "1008200000");
        assert_eq!(spans.as_array().map(Vec::len), Some(2), "no phase spans");
        let attrs = spans[1]["attributes"].to_string();
        assert!(attrs.contains("db.rizzdb.count.ordered_entries"), "{attrs}");
        assert!(attrs.contains("db.rizzdb.phase_ms.ordered_read"), "{attrs}");
        let cache = Mutex::new(None);
        post_otlp(
            &http_agent(),
            &format!("http://{addr}/v1/traces"),
            &payload,
            &cache,
            &mut ExportPhases::default(),
        )
        .expect("post_otlp ok");

        let received = server.join().expect("server join");
        assert!(received.starts_with("POST /v1/traces HTTP/1.1"));
        assert!(received.contains("\"resourceSpans\""));
        assert!(received.contains("\"db.rizzdb.plan\""));
        assert!(received.contains("\"OrderedIndex idx_products_cat_rating\""));
        assert!(received.contains("\"gcp.project_id\""));
        assert!(received.contains("\"demo-project\""));
    }

    /// Phase 67: a slow operation's profile phases become child spans of its span, laid out
    /// from its start; a fast operation and a short phase get none.
    #[test]
    fn a_slow_operation_gets_a_child_span_per_phase() {
        let response = json!({ "queries": [
            {
                "sql": "SELECT 1", "ms": 80.0, "rows": 1, "start_unix_ns": "1010000000",
                "profile": {
                    "phases": [["scan", 60.0, 12], ["aggregate", 15.5, 1], ["plan", 0.2, 1],
                               ["other", 4.3, 1]],
                    "counters": { "scan_rows": 1000 },
                },
            },
            {
                "sql": "SELECT 2", "ms": 5.0, "rows": 1,
                "profile": { "phases": [["scan", 4.0, 1]], "counters": {} },
            },
        ]});
        let db_spans = extract_db_spans(&response);
        assert_eq!(db_spans[0].phases.len(), 4);
        assert_eq!(db_spans[0].counters, vec![("scan_rows".to_owned(), 1000)]);
        let req = CompletedRequest {
            ctx: TraceContext::from_headers(None, None),
            method: "GET".to_owned(),
            path: "/api/analytics".to_owned(),
            query_str: String::new(),
            status: 200,
            start_unix_ns: 1_000_000_000,
            end_unix_ns: 1_200_000_000,
            db_spans,
        };
        let payload = build_otlp_payload(&[req], "rizzdb-demo-shop", None);
        let spans = payload["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("spans")
            .clone();
        let names: Vec<&str> = spans.iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(
            names,
            [
                "GET /api/analytics",
                "rizzdb.phase.scan",
                "rizzdb.phase.aggregate",
                "rizzdb.phase.other",
                "rizzdb.sql",
                "rizzdb.sql",
            ]
        );
        let slow = &spans[4];
        for phase in &spans[1..4] {
            assert_eq!(phase["parentSpanId"], slow["spanId"]);
        }
        assert_eq!(spans[1]["startTimeUnixNano"], "1010000000");
        assert_eq!(spans[1]["endTimeUnixNano"], "1070000000");
        assert_eq!(spans[2]["startTimeUnixNano"], "1070000000");
        assert_eq!(spans[2]["endTimeUnixNano"], "1085500000");
        assert_eq!(spans[3]["endTimeUnixNano"], "1089800000");
    }

    #[test]
    fn export_error_reports_status_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock otlp");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut sock);
            let body = r#"{"error": {"code": 400, "message": "bad span"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
        });
        let payload = json!({ "resourceSpans": [] });
        let err = post_otlp(
            &http_agent(),
            &format!("http://{addr}/v1/traces"),
            &payload,
            &Mutex::new(None),
            &mut ExportPhases::default(),
        )
        .expect_err("400 must be an error");
        server.join().expect("server join");
        assert!(err.starts_with("HTTP 400: "), "{err}");
        assert!(err.contains("bad span"), "{err}");
    }

    #[test]
    fn export_reuses_the_connection_and_reports_partial_success() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock otlp");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            // One connection serves both requests: the client must reuse it.
            let (mut sock, _) = listener.accept().expect("accept");
            let mut seen = Vec::new();
            for body in [
                "{}",
                r#"{"partialSuccess": {"rejectedSpans": "2", "errorMessage": "too old"}}"#,
            ] {
                seen.push(read_http_request(&mut sock));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).expect("write");
            }
            seen
        });
        let agent = http_agent();
        let url = format!("http://{addr}/v1/traces");
        let payload = json!({ "resourceSpans": [] });
        let cache = Mutex::new(None);
        post_otlp(&agent, &url, &payload, &cache, &mut ExportPhases::default())
            .expect("first export ok");
        let err = post_otlp(&agent, &url, &payload, &cache, &mut ExportPhases::default())
            .expect_err("partial success");
        assert!(err.contains("2 spans rejected"), "{err}");
        assert!(err.contains("too old"), "{err}");
        assert_eq!(server.join().expect("server join").len(), 2);
    }
}
