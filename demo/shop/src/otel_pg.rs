//! RizzDB-backed OpenTelemetry (OTLP/HTTP JSON + SQL/FTS query API) showcase over `pgwire`.
//!
//! Stores request traces, child SQL spans, structured logs, and OTLP metrics in column-primary
//! RizzDB tables (`otel_spans`, `otel_logs`, `otel_metrics`) with `ORDERED`, `BITMAP`, and
//! `FULLTEXT` indexes over [`PgPool`]. Request telemetry is enqueued without blocking user
//! requests and flushed asynchronously in batches with periodic TTL retention cleanup.

#![allow(clippy::disallowed_methods)] // demo observability timestamps + background flush thread

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::http_server::percent_decode;
use crate::pg_pool::PgPool;

/// Maximum unauthenticated OTLP/HTTP JSON ingest body size (128 KiB).
pub const MAX_PUBLIC_OTLP_BYTES: usize = 128 * 1024;

/// Default retention window for demo telemetry rows (24 hours).
pub const DEFAULT_RETENTION_SECS: u64 = 86_400;

/// Maximum forward clock skew tolerated on untrusted OTLP timestamps (5 minutes).
const MAX_OTLP_FUTURE_SKEW_NS: i64 = 5 * 60 * 1_000_000_000;

/// Maximum span duration retained when computing `end_ns` from untrusted OTLP payloads (24 hours).
const MAX_OTLP_SPAN_DURATION_NS: i64 = 24 * 3_600 * 1_000_000_000;

/// One row destined for `otel_spans`.
#[derive(Clone, Debug)]
pub struct SpanRow {
    /// Hex trace identifier shared across spans in a request.
    pub trace_id: String,
    /// Hex identifier of this span.
    pub span_id: String,
    /// Hex identifier of the parent span, or empty for root spans.
    pub parent_span_id: String,
    /// Emitting service name (`service.name`).
    pub service: String,
    /// Span operation name.
    pub name: String,
    /// OTLP numeric span kind.
    pub kind: i32,
    /// Span start timestamp in Unix nanoseconds.
    pub start_ns: i64,
    /// Span end timestamp in Unix nanoseconds.
    pub end_ns: i64,
    /// Span duration in microseconds.
    pub duration_us: i64,
    /// OTLP status code (`0`=UNSET, `1`=OK, `2`=ERROR).
    pub status_code: i32,
    /// HTTP method when applicable.
    pub http_method: String,
    /// Normalized HTTP route when applicable.
    pub http_route: String,
    /// HTTP status code when applicable.
    pub http_status: i32,
    /// Executed SQL statement for database spans.
    pub db_statement: String,
    /// Query plan summary for database spans.
    pub db_plan: String,
    /// JSON-serialized span attributes map.
    pub attributes_json: String,
}

/// One row destined for `otel_logs`.
#[derive(Clone, Debug)]
pub struct LogRow {
    /// Log record timestamp in Unix nanoseconds.
    pub timestamp_ns: i64,
    /// Emitting service name.
    pub service: String,
    /// OTLP numeric severity level.
    pub severity_num: i32,
    /// Human-readable severity label (`INFO`, `WARN`, `ERROR`).
    pub severity_text: String,
    /// Correlated trace identifier, if any.
    pub trace_id: String,
    /// Correlated span identifier, if any.
    pub span_id: String,
    /// Log message body indexed by full-text search.
    pub body: String,
    /// JSON-serialized log attributes map.
    pub attributes_json: String,
}

/// One row destined for `otel_metrics`.
#[derive(Clone, Debug)]
pub struct MetricRow {
    /// Data point timestamp in Unix nanoseconds.
    pub timestamp_ns: i64,
    /// Emitting service name.
    pub service: String,
    /// Metric instrument name.
    pub name: String,
    /// Metric type (`gauge`, `sum`, `histogram`).
    pub metric_type: String,
    /// Metric unit string.
    pub unit: String,
    /// Numeric sample value.
    pub value_f64: f64,
    /// Sample count (for histograms or aggregated points).
    pub count: i64,
    /// JSON-serialized data point attributes map.
    pub attributes_json: String,
}

enum WriterMsg {
    Batch {
        spans: Vec<SpanRow>,
        logs: Vec<LogRow>,
    },
    Flush(SyncSender<()>),
    Shutdown,
}

/// Summary of deleted rows from an explicit or periodic retention sweep.
#[derive(Clone, Debug, Default)]
pub struct RetentionReport {
    /// Cutoff timestamp in Unix nanoseconds; rows strictly older are removed.
    pub cutoff_ns: i64,
    /// Deleted rows from `otel_spans`.
    pub deleted_spans: usize,
    /// Deleted rows from `otel_logs`.
    pub deleted_logs: usize,
    /// Deleted rows from `otel_metrics`.
    pub deleted_metrics: usize,
}

/// Shared inner state accessed by both foreground SQL queries and the background batch writer.
struct OtelInner {
    pool: Arc<PgPool>,
    retention_secs: u64,
    schema_ready: AtomicBool,
    schema_lock: Mutex<()>,
    next_span_id: AtomicI64,
    next_log_id: AtomicI64,
    next_metric_id: AtomicI64,
}

impl OtelInner {
    fn ensure_schema(&self) -> Result<(), String> {
        if self.schema_ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.schema_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.schema_ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let statements = [
            "CREATE TABLE IF NOT EXISTS otel_spans (
                id BIGINT PRIMARY KEY,
                trace_id TEXT NOT NULL,
                span_id TEXT NOT NULL,
                parent_span_id TEXT NOT NULL,
                service TEXT NOT NULL,
                name TEXT NOT NULL,
                kind INT NOT NULL,
                start_ns BIGINT NOT NULL,
                end_ns BIGINT NOT NULL,
                duration_us BIGINT NOT NULL,
                status_code INT NOT NULL,
                http_method TEXT NOT NULL,
                http_route TEXT NOT NULL,
                http_status INT NOT NULL,
                db_statement TEXT NOT NULL,
                db_plan TEXT NOT NULL,
                attributes_json TEXT NOT NULL
            ) WITH (storage = 'column')",
            "CREATE TABLE IF NOT EXISTS otel_logs (
                id BIGINT PRIMARY KEY,
                timestamp_ns BIGINT NOT NULL,
                service TEXT NOT NULL,
                severity_num INT NOT NULL,
                severity_text TEXT NOT NULL,
                trace_id TEXT NOT NULL,
                span_id TEXT NOT NULL,
                body TEXT NOT NULL,
                attributes_json TEXT NOT NULL
            ) WITH (storage = 'column')",
            "CREATE TABLE IF NOT EXISTS otel_metrics (
                id BIGINT PRIMARY KEY,
                timestamp_ns BIGINT NOT NULL,
                service TEXT NOT NULL,
                name TEXT NOT NULL,
                metric_type TEXT NOT NULL,
                unit TEXT NOT NULL,
                value_f64 FLOAT NOT NULL,
                count BIGINT NOT NULL,
                attributes_json TEXT NOT NULL
            ) WITH (storage = 'column')",
            "CREATE INDEX IF NOT EXISTS idx_otel_spans_time ON otel_spans USING ORDERED (start_ns)",
            "CREATE INDEX IF NOT EXISTS idx_otel_spans_trace ON otel_spans USING ORDERED (trace_id, start_ns, id)",
            "CREATE INDEX IF NOT EXISTS idx_otel_spans_svc ON otel_spans USING BITMAP (service, status_code, http_status)",
            "CREATE INDEX IF NOT EXISTS idx_otel_logs_time ON otel_logs USING ORDERED (timestamp_ns, id)",
            "CREATE INDEX IF NOT EXISTS idx_otel_logs_trace ON otel_logs USING ORDERED (trace_id, timestamp_ns, id)",
            "CREATE INDEX IF NOT EXISTS idx_otel_logs_svc_sev ON otel_logs USING BITMAP (service, severity_text)",
            "CREATE INDEX IF NOT EXISTS idx_otel_logs_fts ON otel_logs USING FULLTEXT (body, service, attributes_json)",
            "CREATE INDEX IF NOT EXISTS idx_otel_metrics_name_time ON otel_metrics USING ORDERED (name, timestamp_ns)",
            "CREATE INDEX IF NOT EXISTS idx_otel_metrics_svc_name ON otel_metrics USING BITMAP (service, name)",
        ];
        for ddl in statements {
            self.pool.query(ddl)?;
        }
        let max_id = |tbl: &str| -> Result<i64, String> {
            let res = self
                .pool
                .query(&format!("SELECT MAX(id) AS m FROM {tbl}"))?;
            Ok(res.rows.first().and_then(|r| r.get_i64("m")).unwrap_or(0))
        };
        self.next_span_id
            .store(max_id("otel_spans")? + 1, Ordering::Relaxed);
        self.next_log_id
            .store(max_id("otel_logs")? + 1, Ordering::Relaxed);
        self.next_metric_id
            .store(max_id("otel_metrics")? + 1, Ordering::Relaxed);
        self.schema_ready.store(true, Ordering::Release);
        Ok(())
    }

    fn insert_spans(&self, spans: &[SpanRow]) -> Result<usize, String> {
        if spans.is_empty() {
            return Ok(0);
        }
        self.ensure_schema()?;
        let mut inserted = 0usize;
        for chunk in spans.chunks(64) {
            let mut sql = String::from(
                "INSERT INTO otel_spans (id, trace_id, span_id, parent_span_id, service, name, kind, start_ns, end_ns, duration_us, status_code, http_method, http_route, http_status, db_statement, db_plan, attributes_json) VALUES ",
            );
            for (i, sp) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                let id = self.next_span_id.fetch_add(1, Ordering::Relaxed);
                sql.push_str(&format!(
                    "({id},'{}','{}','{}','{}','{}',{},{},{},{},{},'{}','{}',{},'{}','{}','{}')",
                    sql_escape(&sp.trace_id),
                    sql_escape(&sp.span_id),
                    sql_escape(&sp.parent_span_id),
                    sql_escape(&sp.service),
                    sql_escape(&sp.name),
                    sp.kind,
                    sp.start_ns,
                    sp.end_ns,
                    sp.duration_us,
                    sp.status_code,
                    sql_escape(&sp.http_method),
                    sql_escape(&sp.http_route),
                    sp.http_status,
                    sql_escape(&sp.db_statement),
                    sql_escape(&sp.db_plan),
                    sql_escape(&sp.attributes_json),
                ));
            }
            self.pool.query(&sql)?;
            inserted += chunk.len();
        }
        Ok(inserted)
    }

    fn insert_logs(&self, logs: &[LogRow]) -> Result<usize, String> {
        if logs.is_empty() {
            return Ok(0);
        }
        self.ensure_schema()?;
        let mut inserted = 0usize;
        for chunk in logs.chunks(64) {
            let mut sql = String::from(
                "INSERT INTO otel_logs (id, timestamp_ns, service, severity_num, severity_text, trace_id, span_id, body, attributes_json) VALUES ",
            );
            for (i, l) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                let id = self.next_log_id.fetch_add(1, Ordering::Relaxed);
                sql.push_str(&format!(
                    "({id},{},'{}',{},'{}','{}','{}','{}','{}')",
                    l.timestamp_ns,
                    sql_escape(&l.service),
                    l.severity_num,
                    sql_escape(&l.severity_text),
                    sql_escape(&l.trace_id),
                    sql_escape(&l.span_id),
                    sql_escape(&l.body),
                    sql_escape(&l.attributes_json),
                ));
            }
            self.pool.query(&sql)?;
            inserted += chunk.len();
        }
        Ok(inserted)
    }

    fn insert_metrics(&self, metrics: &[MetricRow]) -> Result<usize, String> {
        if metrics.is_empty() {
            return Ok(0);
        }
        self.ensure_schema()?;
        let mut inserted = 0usize;
        for chunk in metrics.chunks(64) {
            let mut sql = String::from(
                "INSERT INTO otel_metrics (id, timestamp_ns, service, name, metric_type, unit, value_f64, count, attributes_json) VALUES ",
            );
            for (i, m) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                let id = self.next_metric_id.fetch_add(1, Ordering::Relaxed);
                let val = if m.value_f64.is_finite() {
                    m.value_f64
                } else {
                    0.0
                };
                sql.push_str(&format!(
                    "({id},{},'{}','{}','{}','{}',{val},{},'{}')",
                    m.timestamp_ns,
                    sql_escape(&m.service),
                    sql_escape(&m.name),
                    sql_escape(&m.metric_type),
                    sql_escape(&m.unit),
                    m.count,
                    sql_escape(&m.attributes_json),
                ));
            }
            self.pool.query(&sql)?;
            inserted += chunk.len();
        }
        Ok(inserted)
    }

    fn enforce_retention(&self, cutoff_ns: i64) -> Result<RetentionReport, String> {
        self.ensure_schema()?;
        let count_older = |tbl: &str, col: &str| -> Result<usize, String> {
            let r = self.pool.query(&format!(
                "SELECT COUNT(*) AS c FROM {tbl} WHERE {col} < {cutoff_ns}"
            ))?;
            Ok(r.rows
                .first()
                .and_then(|row| row.get_i64("c"))
                .unwrap_or(0)
                .max(0) as usize)
        };
        let deleted_spans = count_older("otel_spans", "start_ns")?;
        if deleted_spans > 0 {
            self.pool.query(&format!(
                "DELETE FROM otel_spans WHERE start_ns < {cutoff_ns}"
            ))?;
        }
        let deleted_logs = count_older("otel_logs", "timestamp_ns")?;
        if deleted_logs > 0 {
            self.pool.query(&format!(
                "DELETE FROM otel_logs WHERE timestamp_ns < {cutoff_ns}"
            ))?;
        }
        let deleted_metrics = count_older("otel_metrics", "timestamp_ns")?;
        if deleted_metrics > 0 {
            self.pool.query(&format!(
                "DELETE FROM otel_metrics WHERE timestamp_ns < {cutoff_ns}"
            ))?;
        }
        Ok(RetentionReport {
            cutoff_ns,
            deleted_spans,
            deleted_logs,
            deleted_metrics,
        })
    }
}

/// Parsed Prometheus `/metrics` scrape from `rizzdb-server`.
#[derive(Clone, Debug, Default)]
pub struct ScrapedMetrics {
    /// Metric name to numeric value map.
    pub metrics: HashMap<String, f64>,
    /// Detected runtime memory source (`"cgroup"`, `"host"`, or `"unknown"`).
    pub memory_source: String,
    /// Whether the `/metrics` HTTP scrape succeeded.
    pub reachable: bool,
    /// Raw response body size in bytes.
    pub bytes: usize,
}

#[derive(Default)]
struct SystemSampleTracker {
    prev_cpu: Option<(Instant, f64, f64)>,
    last_cpu_pct: Option<(f64, f64, f64)>,
    last_hist_at: Option<Instant>,
    history: VecDeque<Value>,
}

const MAX_SYSTEM_HISTORY_POINTS: usize = 120;

impl SystemSampleTracker {
    fn observe(
        &mut self,
        now_ms: u64,
        cpu_user_secs: Option<f64>,
        cpu_sys_secs: Option<f64>,
        cpu_count: Option<f64>,
        mem_pct: Option<f64>,
        cache_hit_pct: f64,
    ) -> (Option<f64>, Option<f64>, Option<f64>, Vec<Value>) {
        let now = Instant::now();
        if let (Some(u), Some(s)) = (cpu_user_secs, cpu_sys_secs) {
            if let Some((prev_t, prev_u, prev_s)) = self.prev_cpu {
                let dt = now.duration_since(prev_t).as_secs_f64();
                let du = u - prev_u;
                let ds = s - prev_s;
                if dt >= 0.05 && du >= 0.0 && ds >= 0.0 {
                    let cpus = cpu_count.unwrap_or(1.0).max(0.1);
                    let user_pct = ((du / dt) / cpus * 100.0).clamp(0.0, 100.0);
                    let sys_pct = ((ds / dt) / cpus * 100.0).clamp(0.0, 100.0);
                    let total_pct = (user_pct + sys_pct).clamp(0.0, 100.0);
                    self.last_cpu_pct =
                        Some((round2(total_pct), round2(user_pct), round2(sys_pct)));
                    self.prev_cpu = Some((now, u, s));
                } else if du < 0.0 || ds < 0.0 {
                    // Server restarted (monotonic counter reset); re-seed baseline.
                    self.prev_cpu = Some((now, u, s));
                    self.last_cpu_pct = None;
                }
            } else {
                self.prev_cpu = Some((now, u, s));
            }
        }

        let (cpu_pct, cpu_user_pct, cpu_sys_pct) = match self.last_cpu_pct {
            Some((t, u, s)) => (Some(t), Some(u), Some(s)),
            None => (None, None, None),
        };

        let should_push = self
            .last_hist_at
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2));
        if should_push {
            self.last_hist_at = Some(now);
            if self.history.len() >= MAX_SYSTEM_HISTORY_POINTS {
                self.history.pop_front();
            }
            self.history.push_back(json!({
                "ts_ms": now_ms,
                "cpu_pct": cpu_pct,
                "mem_pct": mem_pct,
                "cache_hit_pct": round2(cache_hit_pct),
            }));
        }

        (
            cpu_pct,
            cpu_user_pct,
            cpu_sys_pct,
            self.history.iter().cloned().collect(),
        )
    }
}

/// RizzDB-backed OpenTelemetry storage and query service over `pgwire`.
pub struct PgOtelStore {
    inner: Arc<OtelInner>,
    tx: SyncSender<WriterMsg>,
    writer: Mutex<Option<JoinHandle<()>>>,
    // lock: leaf — client-side CPU rate delta and 120-point sparkline ring buffer
    system_tracker: Mutex<SystemSampleTracker>,
}

impl PgOtelStore {
    /// Creates a new `PgOtelStore` backed by `pool` with an async batched writer thread and
    /// periodic TTL retention sweeper (`retention_secs`; `0` disables automatic sweeps).
    pub fn new(pool: Arc<PgPool>, retention_secs: u64) -> Self {
        let inner = Arc::new(OtelInner {
            pool,
            retention_secs,
            schema_ready: AtomicBool::new(false),
            schema_lock: Mutex::new(()),
            next_span_id: AtomicI64::new(1),
            next_log_id: AtomicI64::new(1),
            next_metric_id: AtomicI64::new(1),
        });
        let (tx, rx) = mpsc::sync_channel::<WriterMsg>(512);
        let bg = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("pg-otel-writer".to_owned())
            .spawn(move || {
                let mut pending_spans: Vec<SpanRow> = Vec::new();
                let mut pending_logs: Vec<LogRow> = Vec::new();
                let flush_interval = Duration::from_millis(150);
                let sweep_interval = Duration::from_secs(300);
                let mut last_sweep = Instant::now();

                let flush_now = |spans: &mut Vec<SpanRow>, logs: &mut Vec<LogRow>| {
                    if !spans.is_empty() {
                        let _ = bg.insert_spans(spans);
                        spans.clear();
                    }
                    if !logs.is_empty() {
                        let _ = bg.insert_logs(logs);
                        logs.clear();
                    }
                };

                loop {
                    match rx.recv_timeout(flush_interval) {
                        Ok(WriterMsg::Batch { spans, logs }) => {
                            pending_spans.extend(spans);
                            pending_logs.extend(logs);
                            if pending_spans.len() >= 64 || pending_logs.len() >= 64 {
                                flush_now(&mut pending_spans, &mut pending_logs);
                            }
                        }
                        Ok(WriterMsg::Flush(ack)) => {
                            flush_now(&mut pending_spans, &mut pending_logs);
                            let _ = ack.send(());
                        }
                        Ok(WriterMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                            flush_now(&mut pending_spans, &mut pending_logs);
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            flush_now(&mut pending_spans, &mut pending_logs);
                            if bg.retention_secs > 0
                                && bg.schema_ready.load(Ordering::Acquire)
                                && last_sweep.elapsed() >= sweep_interval
                            {
                                last_sweep = Instant::now();
                                let ttl_ns = i64::try_from(bg.retention_secs)
                                    .unwrap_or(86_400)
                                    .saturating_mul(1_000_000_000);
                                let cutoff = now_unix_ns().saturating_sub(ttl_ns);
                                let _ = bg.enforce_retention(cutoff);
                            }
                        }
                    }
                }
            })
            .ok();
        Self {
            inner,
            tx,
            writer: Mutex::new(handle),
            system_tracker: Mutex::new(SystemSampleTracker::default()),
        }
    }

    /// Ensures the column-primary `otel_*` tables and secondary indexes exist on `rizzdb-server`.
    pub fn ensure_schema(&self) -> Result<(), String> {
        self.inner.ensure_schema()
    }

    /// Configured TTL retention window in seconds.
    pub fn retention_secs(&self) -> u64 {
        self.inner.retention_secs
    }

    /// Enqueues request spans and logs for asynchronous batched persistence into RizzDB.
    /// Non-blocking: drops gracefully if the bounded queue is full under burst traffic.
    pub fn record_async(&self, spans: Vec<SpanRow>, logs: Vec<LogRow>) {
        if spans.is_empty() && logs.is_empty() {
            return;
        }
        let _ = self.tx.try_send(WriterMsg::Batch { spans, logs });
    }

    /// Waits briefly for the background writer thread to flush all previously queued batches.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
        if self.tx.send(WriterMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(5));
        }
    }

    /// Ingests an OTLP/HTTP JSON `ExportTraceServiceRequest` (`{"resourceSpans": [...]}`).
    pub fn ingest_traces_json(&self, payload: &Value) -> Result<usize, String> {
        let Some(resource_spans) = payload.get("resourceSpans").and_then(Value::as_array) else {
            return Ok(0);
        };
        let ingest_now_ns = now_unix_ns();
        let mut rows = Vec::new();
        for rs in resource_spans {
            let service = extract_service_name(rs.get("resource"));
            let Some(scope_spans) = rs.get("scopeSpans").and_then(Value::as_array) else {
                continue;
            };
            for ss in scope_spans {
                let Some(spans) = ss.get("spans").and_then(Value::as_array) else {
                    continue;
                };
                for sp in spans {
                    let trace_id = json_str(sp.get("traceId"));
                    let span_id = json_str(sp.get("spanId"));
                    if trace_id.is_empty() || span_id.is_empty() {
                        continue;
                    }
                    let parent_span_id = json_str(sp.get("parentSpanId")).to_owned();
                    let name = json_str(sp.get("name")).to_owned();
                    let kind = json_i64(sp.get("kind")).unwrap_or(0) as i32;
                    let start_ns = clamp_otlp_timestamp_ns(
                        json_i64(sp.get("startTimeUnixNano")),
                        ingest_now_ns,
                    );
                    let end_ns = clamp_otlp_end_ns(
                        json_i64(sp.get("endTimeUnixNano")),
                        start_ns,
                        ingest_now_ns,
                    );
                    let duration_us = end_ns.saturating_sub(start_ns) / 1_000;
                    let status_code = sp
                        .get("status")
                        .and_then(|s| json_i64(s.get("code")))
                        .unwrap_or(0) as i32;
                    let attrs = parse_otlp_attributes(sp.get("attributes"));
                    let http_method = attr_str(&attrs, &["http.request.method", "http.method"]);
                    let http_route = attr_str(&attrs, &["http.route", "url.path", "http.target"]);
                    let http_status =
                        attr_i64(&attrs, &["http.response.status_code", "http.status_code"]) as i32;
                    let db_statement = attr_str(&attrs, &["db.statement"]);
                    let db_plan = attr_str(&attrs, &["db.rizzdb.plan", "rizzdb.plan"]);
                    let attributes_json = if attrs.is_empty() {
                        "{}".to_owned()
                    } else {
                        Value::Object(attrs).to_string()
                    };
                    rows.push(SpanRow {
                        trace_id: trace_id.to_owned(),
                        span_id: span_id.to_owned(),
                        parent_span_id,
                        service: service.clone(),
                        name,
                        kind,
                        start_ns,
                        end_ns,
                        duration_us,
                        status_code,
                        http_method,
                        http_route,
                        http_status,
                        db_statement,
                        db_plan,
                        attributes_json,
                    });
                }
            }
        }
        self.inner.insert_spans(&rows)
    }

    /// Ingests an OTLP/HTTP JSON `ExportLogsServiceRequest` (`{"resourceLogs": [...]}`).
    pub fn ingest_logs_json(&self, payload: &Value) -> Result<usize, String> {
        let Some(resource_logs) = payload.get("resourceLogs").and_then(Value::as_array) else {
            return Ok(0);
        };
        let ingest_now_ns = now_unix_ns();
        let mut rows = Vec::new();
        for rl in resource_logs {
            let service = extract_service_name(rl.get("resource"));
            let Some(scope_logs) = rl.get("scopeLogs").and_then(Value::as_array) else {
                continue;
            };
            for sl in scope_logs {
                let Some(records) = sl.get("logRecords").and_then(Value::as_array) else {
                    continue;
                };
                for rec in records {
                    let raw_ts = json_i64(rec.get("timeUnixNano"))
                        .filter(|&ts| ts > 0)
                        .or_else(|| json_i64(rec.get("observedTimeUnixNano")));
                    let timestamp_ns = clamp_otlp_timestamp_ns(raw_ts, ingest_now_ns);
                    let severity_num = json_i64(rec.get("severityNumber")).unwrap_or(9) as i32;
                    let severity_text =
                        normalize_severity(json_str(rec.get("severityText")), severity_num)
                            .to_owned();
                    let trace_id = json_str(rec.get("traceId")).to_owned();
                    let span_id = json_str(rec.get("spanId")).to_owned();
                    let body = extract_any_value_text(rec.get("body"));
                    let attrs = parse_otlp_attributes(rec.get("attributes"));
                    let attributes_json = if attrs.is_empty() {
                        "{}".to_owned()
                    } else {
                        Value::Object(attrs).to_string()
                    };
                    rows.push(LogRow {
                        timestamp_ns,
                        service: service.clone(),
                        severity_num,
                        severity_text,
                        trace_id,
                        span_id,
                        body,
                        attributes_json,
                    });
                }
            }
        }
        self.inner.insert_logs(&rows)
    }

    /// Ingests an OTLP/HTTP JSON `ExportMetricsServiceRequest` (`{"resourceMetrics": [...]}`).
    pub fn ingest_metrics_json(&self, payload: &Value) -> Result<usize, String> {
        let Some(resource_metrics) = payload.get("resourceMetrics").and_then(Value::as_array)
        else {
            return Ok(0);
        };
        let ingest_now_ns = now_unix_ns();
        let mut rows = Vec::new();
        for rm in resource_metrics {
            let service = extract_service_name(rm.get("resource"));
            let Some(scope_metrics) = rm.get("scopeMetrics").and_then(Value::as_array) else {
                continue;
            };
            for sm in scope_metrics {
                let Some(metrics) = sm.get("metrics").and_then(Value::as_array) else {
                    continue;
                };
                for m in metrics {
                    let name = json_str(m.get("name"));
                    if name.is_empty() {
                        continue;
                    }
                    let unit = json_str(m.get("unit")).to_owned();
                    for (key, kind_str) in [("gauge", "gauge"), ("sum", "sum")] {
                        if let Some(dps) = m
                            .get(key)
                            .and_then(|o| o.get("dataPoints"))
                            .and_then(Value::as_array)
                        {
                            for dp in dps {
                                let timestamp_ns = clamp_otlp_timestamp_ns(
                                    json_i64(dp.get("timeUnixNano")),
                                    ingest_now_ns,
                                );
                                let value_f64 = json_f64(dp.get("asDouble"))
                                    .or_else(|| json_i64(dp.get("asInt")).map(|i| i as f64))
                                    .unwrap_or(0.0);
                                let attrs = parse_otlp_attributes(dp.get("attributes"));
                                let attributes_json = if attrs.is_empty() {
                                    "{}".to_owned()
                                } else {
                                    Value::Object(attrs).to_string()
                                };
                                rows.push(MetricRow {
                                    timestamp_ns,
                                    service: service.clone(),
                                    name: name.to_owned(),
                                    metric_type: kind_str.to_owned(),
                                    unit: unit.clone(),
                                    value_f64,
                                    count: 1,
                                    attributes_json,
                                });
                            }
                        }
                    }
                    if let Some(dps) = m
                        .get("histogram")
                        .and_then(|o| o.get("dataPoints"))
                        .and_then(Value::as_array)
                    {
                        for dp in dps {
                            let timestamp_ns = clamp_otlp_timestamp_ns(
                                json_i64(dp.get("timeUnixNano")),
                                ingest_now_ns,
                            );
                            let count = json_i64(dp.get("count")).unwrap_or(1).max(1);
                            let sum_val = json_f64(dp.get("sum")).unwrap_or(0.0);
                            let avg_val = sum_val / (count as f64);
                            let mut attrs = parse_otlp_attributes(dp.get("attributes"));
                            attrs.insert("histogram.sum".to_owned(), json!(sum_val));
                            attrs.insert("histogram.count".to_owned(), json!(count));
                            if let Some(mn) = json_f64(dp.get("min")) {
                                attrs.insert("histogram.min".to_owned(), json!(mn));
                            }
                            if let Some(mx) = json_f64(dp.get("max")) {
                                attrs.insert("histogram.max".to_owned(), json!(mx));
                            }
                            rows.push(MetricRow {
                                timestamp_ns,
                                service: service.clone(),
                                name: name.to_owned(),
                                metric_type: "histogram".to_owned(),
                                unit: unit.clone(),
                                value_f64: avg_val,
                                count,
                                attributes_json: Value::Object(attrs).to_string(),
                            });
                        }
                    }
                }
            }
        }
        self.inner.insert_metrics(&rows)
    }

    /// Deletes telemetry rows strictly older than `cutoff_ns`.
    pub fn enforce_retention(&self, cutoff_ns: i64) -> Result<RetentionReport, String> {
        self.flush();
        self.inner.enforce_retention(cutoff_ns)
    }

    /// Queries `/api/otel/overview` over RizzDB column-primary tables and merges scraped server
    /// Prometheus `/metrics`.
    pub fn overview(&self, query_str: &str, scraped: &ScrapedMetrics) -> Result<Value, String> {
        self.flush();
        self.inner.ensure_schema()?;
        let params = parse_query_params(query_str);
        let window_secs = params
            .get("window_secs")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(900)
            .clamp(60, 86_400);
        let service_filter = params
            .get("service")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());

        let now_ns = now_unix_ns();
        let cutoff_ns = now_ns.saturating_sub(window_secs.saturating_mul(1_000_000_000));
        let svc_clause = service_filter
            .map(|s| format!(" AND service = '{}'", sql_escape(s)))
            .unwrap_or_default();

        let spans_res = self.inner.pool.query(&format!(
            "SELECT trace_id, parent_span_id, service, name, start_ns, duration_us, status_code, http_route, http_status, db_statement \
             FROM otel_spans WHERE start_ns >= {cutoff_ns}{svc_clause} ORDER BY start_ns DESC LIMIT 5000"
        ))?;

        let mut services_set: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut root_spans: Vec<(String, i64, f64, bool)> = Vec::new();
        let mut db_durations: Vec<f64> = Vec::new();
        let mut trace_db_stats: HashMap<String, (usize, f64)> = HashMap::new();
        let mut root_trace_ids: Vec<(String, i64, f64, bool, String)> = Vec::new();

        for r in &spans_res.rows {
            let svc = r.get_str("service").unwrap_or("").to_owned();
            if !svc.is_empty() {
                services_set.insert(svc);
            }
            let tid = r.get_str("trace_id").unwrap_or("").to_owned();
            let parent = r.get_str("parent_span_id").unwrap_or("");
            let start_ns = r.get_i64("start_ns").unwrap_or(0);
            let dur_ms = (r.get_i64("duration_us").unwrap_or(0).max(0) as f64) / 1_000.0;
            let status_code = r.get_i64("status_code").unwrap_or(0);
            let http_status = r.get_i64("http_status").unwrap_or(0);
            let db_stmt = r.get_str("db_statement").unwrap_or("");
            let is_err = status_code == 2 || http_status >= 400;

            if !db_stmt.is_empty() {
                db_durations.push(dur_ms);
                let e = trace_db_stats.entry(tid.clone()).or_insert((0, 0.0));
                e.0 += 1;
                e.1 += dur_ms;
            }
            if parent.is_empty() {
                let route = {
                    let hr = r.get_str("http_route").unwrap_or("");
                    if hr.is_empty() {
                        r.get_str("name").unwrap_or("/").to_owned()
                    } else {
                        hr.to_owned()
                    }
                };
                root_spans.push((route.clone(), start_ns, dur_ms, !is_err));
                root_trace_ids.push((tid, start_ns, dur_ms, !is_err, route));
            }
        }

        let log_res = self.inner.pool.query(&format!(
            "SELECT COUNT(*) AS total, SUM(CASE WHEN severity_text IN ('ERROR', 'FATAL') THEN 1 ELSE 0 END) AS errs \
             FROM otel_logs WHERE timestamp_ns >= {cutoff_ns}{svc_clause}"
        ))?;
        let total_logs = log_res
            .rows
            .first()
            .and_then(|r| r.get_i64("total"))
            .unwrap_or(0)
            .max(0) as usize;
        let error_logs = log_res
            .rows
            .first()
            .and_then(|r| r.get_i64("errs"))
            .unwrap_or(0)
            .max(0) as usize;

        let met_res = self.inner.pool.query(&format!(
            "SELECT COUNT(*) AS total FROM otel_metrics WHERE timestamp_ns >= {cutoff_ns}{svc_clause}"
        ))?;
        let stored_metrics = met_res
            .rows
            .first()
            .and_then(|r| r.get_i64("total"))
            .unwrap_or(0)
            .max(0) as usize;

        let total_spans = spans_res.rows.len();
        let total_requests = root_spans.len();
        let error_requests = root_spans.iter().filter(|(_, _, _, ok)| !*ok).count();
        let error_rate_pct = if total_requests == 0 {
            0.0
        } else {
            (error_requests as f64 / total_requests as f64) * 100.0
        };
        let mut durs: Vec<f64> = root_spans.iter().map(|(_, _, d, _)| *d).collect();
        durs.sort_by(f64::total_cmp);
        let p50_ms = percentile(&durs, 0.50);
        let p95_ms = percentile(&durs, 0.95);
        let p99_ms = percentile(&durs, 0.99);
        let avg_ms = if durs.is_empty() {
            0.0
        } else {
            durs.iter().sum::<f64>() / durs.len() as f64
        };
        let db_spans = db_durations.len();
        let avg_db_ms = if db_spans == 0 {
            0.0
        } else {
            db_durations.iter().sum::<f64>() / db_spans as f64
        };

        let mut by_route: HashMap<&str, Vec<(f64, bool)>> = HashMap::new();
        for (route, _, dur, ok) in &root_spans {
            by_route
                .entry(route.as_str())
                .or_default()
                .push((*dur, *ok));
        }
        let mut routes: Vec<Value> = by_route
            .into_iter()
            .map(|(route, list)| {
                let reqs = list.len();
                let errs = list.iter().filter(|(_, ok)| !*ok).count();
                let mut rd: Vec<f64> = list.iter().map(|(d, _)| *d).collect();
                rd.sort_by(f64::total_cmp);
                json!({
                    "route": route,
                    "requests": reqs,
                    "errors": errs,
                    "error_rate_pct": if reqs == 0 { 0.0 } else { round2((errs as f64 / reqs as f64) * 100.0) },
                    "p50_ms": round2(percentile(&rd, 0.50)),
                    "p95_ms": round2(percentile(&rd, 0.95)),
                    "p99_ms": round2(percentile(&rd, 0.99)),
                })
            })
            .collect();
        routes.sort_by(|a, b| {
            b["requests"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["requests"].as_u64().unwrap_or(0))
        });

        let bucket_count = 12usize;
        let cutoff_ms = (cutoff_ns / 1_000_000).max(0) as u64;
        let bucket_ms = ((window_secs as u64 * 1_000) / bucket_count as u64).max(1_000);
        let mut buckets = Vec::with_capacity(bucket_count);
        for i in 0..bucket_count {
            let b_start = cutoff_ms + (i as u64) * bucket_ms;
            let b_end = b_start + bucket_ms;
            let mut bd = Vec::new();
            let mut errs = 0usize;
            let mut b_db_ms = 0.0;
            let mut b_db_cnt = 0usize;
            for (tid, start_ns, dur, ok, _) in &root_trace_ids {
                let ts_ms = (*start_ns / 1_000_000).max(0) as u64;
                if ts_ms >= b_start && ts_ms < b_end {
                    bd.push(*dur);
                    if !*ok {
                        errs += 1;
                    }
                    if let Some((cnt, sum)) = trace_db_stats.get(tid) {
                        b_db_cnt += *cnt;
                        b_db_ms += *sum;
                    }
                }
            }
            bd.sort_by(f64::total_cmp);
            buckets.push(json!({
                "ts_ms": b_start,
                "requests": bd.len(),
                "errors": errs,
                "p50_ms": round2(percentile(&bd, 0.50)),
                "p95_ms": round2(percentile(&bd, 0.95)),
                "p99_ms": round2(percentile(&bd, 0.99)),
                "avg_db_ms": if b_db_cnt == 0 { 0.0 } else { round2(b_db_ms / b_db_cnt as f64) },
            }));
        }

        let m = &scraped.metrics;
        let reachable = scraped.reachable;
        let metrics_bytes = scraped.bytes;
        let metric_u64 = |k: &str| m.get(k).copied().unwrap_or(0.0).max(0.0) as u64;
        let metric_opt_u64 = |k: &str| m.get(k).copied().map(|v| v.max(0.0) as u64);
        let cache_hits = metric_u64("rizzdb_block_cache_hits_total");
        let cache_misses = metric_u64("rizzdb_block_cache_misses_total");
        let cache_total = cache_hits + cache_misses;
        let cache_hit_pct = if cache_total == 0 {
            0.0
        } else {
            (cache_hits as f64 / cache_total as f64) * 100.0
        };
        let rows_examined = metric_u64("rizzdb_lsm_scan_rows_examined_total");
        let rows_skipped = metric_u64("rizzdb_lsm_scan_rows_skipped_total");
        let zone_map_skip_pct = if rows_examined + rows_skipped == 0 {
            None
        } else {
            Some(round2(
                (rows_skipped as f64 / (rows_examined + rows_skipped) as f64) * 100.0,
            ))
        };
        let assigned_ts = metric_u64("rizzdb_assigned_ts");
        let durable_ts = metric_u64("rizzdb_durable_ts");
        let visible_ts = metric_u64("rizzdb_visible_ts");
        let version_horizon = metric_u64("rizzdb_version_horizon");
        let durability_lag = assigned_ts.saturating_sub(durable_ts);
        let horizon_lag = visible_ts.saturating_sub(version_horizon);
        let pins_rw = metric_u64("rizzdb_pins_read_write");
        let pins_ro = metric_u64("rizzdb_pins_read_only");
        let ret_retained = metric_u64("rizzdb_retention_retained_bytes");
        let ret_live = metric_u64("rizzdb_retention_live_bytes");
        let ret_budget = metric_u64("rizzdb_retention_budget_bytes");
        let ret_over_budget = ret_budget > 0 && ret_retained > ret_budget;
        let lsm_stalls = metric_u64("rizzdb_lsm_stalls_total");
        let lsm_flush_bytes = metric_u64("rizzdb_lsm_flush_bytes_total");
        let lsm_compaction_bytes = metric_u64("rizzdb_lsm_compaction_bytes_total");
        let lsm_write_amp = (lsm_flush_bytes > 0).then(|| {
            round2((lsm_flush_bytes + lsm_compaction_bytes) as f64 / lsm_flush_bytes as f64)
        });

        let mut status_reasons: Vec<String> = Vec::new();
        if !reachable {
            status_reasons.push("metrics endpoint unreachable".to_owned());
        }
        if ret_over_budget {
            status_reasons.push("MVCC retention over budget".to_owned());
        }
        if lsm_stalls > 0 {
            status_reasons.push(format!("{lsm_stalls} LSM write stalls"));
        }

        // Build `system` payload from scraped server `process_*`, `rizzdb_runtime_*`, and
        // `rizzdb_storage_*` metrics (`docs/internals/memory-and-io.md`), computing CPU delta % and sparklines here so
        // `rizzdb-server` stays stateless.
        let system_json = if reachable && m.contains_key("process_start_time_seconds") {
            let now_ms = (now_ns / 1_000_000).max(0) as u64;
            let now_secs = now_ms / 1_000;
            let start_secs = metric_u64("process_start_time_seconds");
            let uptime_secs = now_secs.saturating_sub(start_secs);
            let cpu_count = m.get("rizzdb_runtime_cpu_limit").copied();
            let cpu_user_secs = m.get("process_cpu_user_seconds_total").copied();
            let cpu_sys_secs = m.get("process_cpu_system_seconds_total").copied();

            let rss_bytes = metric_opt_u64("process_resident_memory_bytes");
            let peak_rss_bytes = metric_opt_u64("process_resident_memory_peak_bytes");
            let memory_source = if scraped.memory_source.is_empty() {
                "unknown"
            } else {
                scraped.memory_source.as_str()
            };
            let memory_limit_bytes = metric_opt_u64("rizzdb_runtime_memory_limit_bytes");
            let cgroup_used = metric_opt_u64("rizzdb_runtime_cgroup_memory_bytes");
            let cgroup_peak = metric_opt_u64("rizzdb_runtime_cgroup_memory_peak_bytes");
            let host_avail = metric_opt_u64("rizzdb_runtime_host_memory_available_bytes");

            let memory_used_bytes = if memory_source == "cgroup" {
                cgroup_used.or(rss_bytes)
            } else {
                rss_bytes
            };
            let memory_peak_bytes = if memory_source == "cgroup" {
                cgroup_peak.or(peak_rss_bytes)
            } else {
                peak_rss_bytes
            };
            let memory_available_bytes = if memory_source == "cgroup" {
                memory_limit_bytes
                    .zip(memory_used_bytes)
                    .map(|(lim, used)| lim.saturating_sub(used))
            } else {
                host_avail.or_else(|| {
                    memory_limit_bytes
                        .zip(memory_used_bytes)
                        .map(|(lim, used)| lim.saturating_sub(used))
                })
            };
            let memory_utilization_pct =
                memory_used_bytes
                    .zip(memory_limit_bytes)
                    .and_then(|(used, lim)| {
                        (lim > 0).then(|| round2(((used as f64 / lim as f64) * 100.0).min(100.0)))
                    });

            let disk_total_bytes = metric_opt_u64("rizzdb_storage_disk_total_bytes");
            let disk_available_bytes = metric_opt_u64("rizzdb_storage_disk_available_bytes");
            let disk_used_bytes = disk_total_bytes
                .zip(disk_available_bytes)
                .map(|(t, a)| t.saturating_sub(a));
            let disk_utilization_pct = disk_used_bytes.zip(disk_total_bytes).and_then(|(u, t)| {
                (t > 0).then(|| round2(((u as f64 / t as f64) * 100.0).min(100.0)))
            });
            if let Some(dp) = disk_utilization_pct
                && dp >= 90.0
            {
                status_reasons.push(format!("disk {dp:.1}% full"));
            }

            let has_db_footprint = m.contains_key("rizzdb_storage_db_total_bytes");
            let db_total_bytes =
                has_db_footprint.then(|| metric_u64("rizzdb_storage_db_total_bytes"));
            let db_data_bytes =
                has_db_footprint.then(|| metric_u64("rizzdb_storage_db_data_bytes"));
            let db_wal_bytes = has_db_footprint.then(|| metric_u64("rizzdb_storage_db_wal_bytes"));
            let db_index_bytes =
                has_db_footprint.then(|| metric_u64("rizzdb_storage_db_index_bytes"));
            let db_other_bytes =
                has_db_footprint.then(|| metric_u64("rizzdb_storage_db_other_bytes"));
            let db_file_count = has_db_footprint.then(|| metric_u64("rizzdb_storage_db_files"));

            let threads = metric_opt_u64("process_threads");
            let open_fds = metric_opt_u64("process_open_fds");
            let max_fds = metric_opt_u64("process_max_fds");

            let (cpu_pct, cpu_user_pct, cpu_sys_pct, history) = self
                .system_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(
                    now_ms,
                    cpu_user_secs,
                    cpu_sys_secs,
                    cpu_count,
                    memory_utilization_pct,
                    cache_hit_pct,
                );

            Some(json!({
                "cpu_utilization_pct": cpu_pct,
                "cpu_user_pct": cpu_user_pct,
                "cpu_sys_pct": cpu_sys_pct,
                "cpu_count": cpu_count.map(round2),
                "rss_bytes": rss_bytes,
                "peak_rss_bytes": peak_rss_bytes,
                "memory_used_bytes": memory_used_bytes,
                "memory_peak_bytes": memory_peak_bytes,
                "memory_limit_bytes": memory_limit_bytes,
                "memory_available_bytes": memory_available_bytes,
                "memory_utilization_pct": memory_utilization_pct,
                "memory_source": memory_source,
                "disk_total_bytes": disk_total_bytes,
                "disk_used_bytes": disk_used_bytes,
                "disk_available_bytes": disk_available_bytes,
                "disk_utilization_pct": disk_utilization_pct,
                "db_total_bytes": db_total_bytes,
                "db_data_bytes": db_data_bytes,
                "db_wal_bytes": db_wal_bytes,
                "db_index_bytes": db_index_bytes,
                "db_other_bytes": db_other_bytes,
                "db_file_count": db_file_count,
                "uptime_secs": uptime_secs,
                "open_ms": Value::Null,
                "threads": threads,
                "open_fds": open_fds,
                "max_fds": max_fds,
                "history": history,
            }))
        } else {
            None
        };

        let status = if status_reasons.is_empty() {
            "healthy"
        } else {
            "warning"
        };

        let mut services: Vec<String> = services_set.into_iter().collect();
        if services.is_empty() {
            services = vec!["rizzdb-demo-shop".to_owned(), "rizzdb-server".to_owned()];
        }

        let mut eng = Map::new();
        eng.insert("assigned_ts".into(), json!(assigned_ts));
        eng.insert("durable_ts".into(), json!(durable_ts));
        eng.insert("visible_ts".into(), json!(visible_ts));
        eng.insert("durability_lag".into(), json!(durability_lag));
        eng.insert(
            "wal_appended_bytes".into(),
            json!(metric_u64("rizzdb_wal_appended_bytes_total")),
        );
        eng.insert(
            "wal_retained_bytes".into(),
            json!(metric_u64("rizzdb_wal_retained_bytes")),
        );
        eng.insert(
            "wal_segment_size_bytes".into(),
            json!(metric_u64("rizzdb_wal_segment_size_bytes")),
        );
        eng.insert(
            "lsm_flushes".into(),
            json!(metric_u64("rizzdb_lsm_flushes_total")),
        );
        eng.insert("lsm_flush_bytes".into(), json!(lsm_flush_bytes));
        eng.insert(
            "lsm_compactions".into(),
            json!(metric_u64("rizzdb_lsm_compactions_total")),
        );
        eng.insert("lsm_compaction_bytes".into(), json!(lsm_compaction_bytes));
        eng.insert("lsm_write_amp".into(), json!(lsm_write_amp));
        eng.insert(
            "lsm_memtable_bytes".into(),
            json!(metric_u64("rizzdb_lsm_memtable_bytes")),
        );
        eng.insert(
            "lsm_write_buffer_bytes".into(),
            json!(metric_u64("rizzdb_lsm_write_buffer_bytes")),
        );
        eng.insert("lsm_stalls".into(), json!(lsm_stalls));
        eng.insert(
            "lsm_open_run_files".into(),
            json!(metric_u64("rizzdb_lsm_open_run_files")),
        );
        eng.insert(
            "lsm_max_open_runs".into(),
            json!(metric_u64("rizzdb_lsm_max_open_runs")),
        );
        eng.insert("cache_hit_pct".into(), json!(round2(cache_hit_pct)));
        eng.insert(
            "cache_bytes".into(),
            json!(metric_u64("rizzdb_block_cache_bytes")),
        );
        eng.insert(
            "cache_capacity_bytes".into(),
            json!(metric_u64("rizzdb_block_cache_capacity_bytes")),
        );
        eng.insert(
            "cache_blocks".into(),
            json!(metric_u64("rizzdb_block_cache_blocks")),
        );
        eng.insert("cache_hits".into(), json!(cache_hits));
        eng.insert("cache_misses".into(), json!(cache_misses));
        eng.insert(
            "cache_evictions".into(),
            json!(metric_u64("rizzdb_block_cache_evictions_total")),
        );
        eng.insert(
            "query_memory_used_bytes".into(),
            json!(metric_u64("rizzdb_query_memory_used_bytes")),
        );
        eng.insert(
            "query_memory_limit_bytes".into(),
            json!(metric_opt_u64("rizzdb_query_memory_limit_bytes")),
        );
        eng.insert(
            "index_scans".into(),
            json!(metric_u64("rizzdb_index_scans_total")),
        );
        eng.insert(
            "index_representation_bytes".into(),
            json!(metric_u64("rizzdb_index_representation_bytes")),
        );
        eng.insert("active_pins".into(), json!(pins_rw + pins_ro));
        eng.insert("pins_read_write".into(), json!(pins_rw));
        eng.insert("pins_read_only".into(), json!(pins_ro));
        eng.insert("horizon_lag".into(), json!(horizon_lag));
        eng.insert("retention_retained_bytes".into(), json!(ret_retained));
        eng.insert("retention_live_bytes".into(), json!(ret_live));
        eng.insert("retention_budget_bytes".into(), json!(ret_budget));
        eng.insert("retention_over_budget".into(), json!(ret_over_budget));
        eng.insert(
            "gc_passes".into(),
            json!(metric_u64("rizzdb_gc_passes_total")),
        );
        eng.insert(
            "gc_versions_removed".into(),
            json!(metric_u64("rizzdb_gc_versions_removed_total")),
        );
        eng.insert("scan_rows_examined".into(), json!(rows_examined));
        eng.insert("scan_rows_skipped".into(), json!(rows_skipped));
        eng.insert("zone_map_skip_pct".into(), json!(zone_map_skip_pct));
        eng.insert("status".into(), json!(status));
        eng.insert("status_reasons".into(), json!(status_reasons));
        let engine_json = Value::Object(eng);

        let mut resp = json!({
            "mode": "pgwire",
            "storage": "rizzdb-column",
            "window_secs": window_secs,
            "services": services,
            "spans_recorded": total_spans,
            "server_metrics_reachable": reachable,
            "server_metrics_bytes": metrics_bytes,
            "kpis": {
                "total_requests": total_requests,
                "error_requests": error_requests,
                "error_rate_pct": round2(error_rate_pct),
                "throughput_rps": round2(total_requests as f64 / window_secs as f64),
                "p50_ms": round2(p50_ms),
                "p95_ms": round2(p95_ms),
                "p99_ms": round2(p99_ms),
                "avg_ms": round2(avg_ms),
                "total_spans": total_spans,
                "db_spans": db_spans,
                "avg_db_ms": round2(avg_db_ms),
                "total_logs": total_logs,
                "error_logs": error_logs,
                "total_metrics": stored_metrics + m.len(),
            },
            "buckets": buckets,
            "routes": routes,
            "engine": engine_json,
        });
        if let (Some(sys), Some(obj)) = (system_json, resp.as_object_mut()) {
            obj.insert("system".to_owned(), sys);
        }
        Ok(resp)
    }

    /// Queries `/api/otel/traces` from `otel_spans` over `pgwire`.
    pub fn list_traces(&self, query_str: &str) -> Result<Value, String> {
        self.flush();
        self.inner.ensure_schema()?;
        let params = parse_query_params(query_str);
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 200);
        let window_secs = params
            .get("window_secs")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(3600)
            .clamp(60, 86_400);
        let service = params
            .get("service")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let q = params
            .get("q")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let status_filter = params
            .get("status")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let min_ms = params
            .get("min_ms")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let cutoff_ns = now_unix_ns().saturating_sub(window_secs.saturating_mul(1_000_000_000));
        let mut conds = vec![
            format!("start_ns >= {cutoff_ns}"),
            "parent_span_id = ''".to_owned(),
        ];
        if let Some(svc) = service {
            conds.push(format!("service = '{}'", sql_escape(svc)));
        }
        if status_filter == "error" {
            conds.push("(status_code = 2 OR http_status >= 400)".to_owned());
        } else if status_filter == "ok" {
            conds.push("(status_code <> 2 AND http_status < 400)".to_owned());
        }
        if min_ms > 0.0 {
            let min_us = (min_ms * 1_000.0) as i64;
            conds.push(format!("duration_us >= {min_us}"));
        }
        let fetch_limit = if q.is_empty() {
            limit
        } else {
            (limit * 8).min(2000)
        };
        let res = self.inner.pool.query(&format!(
            "SELECT trace_id, service, name, http_route, http_status, status_code, start_ns, duration_us \
             FROM otel_spans WHERE {} ORDER BY start_ns DESC, id DESC LIMIT {fetch_limit}",
            conds.join(" AND ")
        ))?;

        let mut filtered_roots = Vec::new();
        for r in &res.rows {
            let tid = r.get_str("trace_id").unwrap_or("").to_owned();
            let route = {
                let hr = r.get_str("http_route").unwrap_or("");
                if hr.is_empty() {
                    r.get_str("name").unwrap_or("").to_owned()
                } else {
                    hr.to_owned()
                }
            };
            let name = r.get_str("name").unwrap_or("").to_owned();
            if !q.is_empty()
                && !route.to_ascii_lowercase().contains(&q)
                && !name.to_ascii_lowercase().contains(&q)
                && !tid.to_ascii_lowercase().contains(&q)
            {
                continue;
            }
            filtered_roots.push((r, tid, route, name));
            if filtered_roots.len() >= limit {
                break;
            }
        }

        // Count child spans & DB spans per returned trace_id in one IN-list query.
        let mut span_counts: HashMap<String, (usize, usize)> = HashMap::new();
        if !filtered_roots.is_empty() {
            let in_list = filtered_roots
                .iter()
                .map(|(_, tid, _, _)| format!("'{}'", sql_escape(tid)))
                .collect::<Vec<_>>()
                .join(",");
            if let Ok(cnt_res) = self.inner.pool.query(&format!(
                "SELECT trace_id, COUNT(*) AS total_spans, \
                 SUM(CASE WHEN db_statement <> '' THEN 1 ELSE 0 END) AS db_spans \
                 FROM otel_spans WHERE trace_id IN ({in_list}) GROUP BY trace_id"
            )) {
                for r in &cnt_res.rows {
                    let tid = r.get_str("trace_id").unwrap_or("").to_owned();
                    let ts = r.get_i64("total_spans").unwrap_or(1).max(1) as usize;
                    let ds = r.get_i64("db_spans").unwrap_or(0).max(0) as usize;
                    span_counts.insert(tid, (ts, ds));
                }
            }
        }

        let traces: Vec<Value> = filtered_roots
            .into_iter()
            .map(|(r, tid, route, name)| {
                let http_status = r.get_i64("http_status").unwrap_or(0);
                let status_code = r.get_i64("status_code").unwrap_or(0);
                let ok = status_code != 2 && http_status < 400;
                let start_ms = (r.get_i64("start_ns").unwrap_or(0) / 1_000_000).max(0) as u64;
                let duration_ms = (r.get_i64("duration_us").unwrap_or(0).max(0) as f64) / 1_000.0;
                let (span_count, db_span_count) = span_counts.get(&tid).copied().unwrap_or((1, 0));
                json!({
                    "trace_id": tid,
                    "service": r.get_str("service").unwrap_or("rizzdb-demo-shop"),
                    "name": name,
                    "route": route,
                    "http_status": http_status,
                    "status": if ok { "ok" } else { "error" },
                    "start_ms": start_ms,
                    "duration_ms": round2(duration_ms),
                    "span_count": span_count,
                    "db_span_count": db_span_count,
                })
            })
            .collect();
        Ok(json!({
            "traces": traces,
            "total": traces.len(),
            "has_more": false,
            "next_cursor": null,
        }))
    }

    /// Queries `/api/otel/traces/:id` returning the full ordered span waterfall from `otel_spans`.
    pub fn get_trace(&self, trace_id: &str) -> Result<Value, String> {
        self.flush();
        self.inner.ensure_schema()?;
        let res = self.inner.pool.query(&format!(
            "SELECT span_id, parent_span_id, service, name, kind, start_ns, duration_us, status_code, \
             http_method, http_route, http_status, db_statement, db_plan, attributes_json \
             FROM otel_spans WHERE trace_id = '{}' ORDER BY start_ns ASC, id ASC LIMIT 500",
            sql_escape(trace_id)
        ))?;
        if res.rows.is_empty() {
            return Err("trace not found".to_owned());
        }
        let min_start_ns = res
            .rows
            .iter()
            .filter_map(|r| r.get_i64("start_ns"))
            .min()
            .unwrap_or(0);
        let spans: Vec<Value> = res
            .rows
            .iter()
            .map(|r| {
                let start_ns = r.get_i64("start_ns").unwrap_or(min_start_ns);
                let start_ms = (start_ns / 1_000_000).max(0) as u64;
                let offset_ms = (start_ns.saturating_sub(min_start_ns) as f64) / 1_000_000.0;
                let duration_ms = (r.get_i64("duration_us").unwrap_or(0).max(0) as f64) / 1_000.0;
                let status_code = r.get_i64("status_code").unwrap_or(1);
                let http_status = r.get_i64("http_status").unwrap_or(0);
                let ok = status_code != 2 && http_status < 400;
                let db_stmt = r.get_str("db_statement").unwrap_or("");
                let attrs: Value = r
                    .get_str("attributes_json")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                json!({
                    "span_id": r.get_str("span_id").unwrap_or(""),
                    "parent_span_id": r.get_str("parent_span_id").unwrap_or(""),
                    "service": r.get_str("service").unwrap_or(""),
                    "name": r.get_str("name").unwrap_or(""),
                    "kind": r.get_i64("kind").unwrap_or(0),
                    "start_ms": start_ms,
                    "offset_ms": round2(offset_ms),
                    "duration_ms": round2(duration_ms),
                    "status": if ok { "ok" } else { "error" },
                    "status_code": status_code,
                    "http_method": r.get_str("http_method").unwrap_or(""),
                    "http_route": r.get_str("http_route").unwrap_or(""),
                    "http_status": http_status,
                    "db_system": if db_stmt.is_empty() { "" } else { "rizzdb" },
                    "db_statement": db_stmt,
                    "db_plan": r.get_str("db_plan").unwrap_or(""),
                    "attributes": attrs,
                })
            })
            .collect();
        Ok(json!({
            "trace_id": trace_id,
            "spans": spans,
        }))
    }

    /// Queries `/api/otel/logs` from `otel_logs` over `pgwire`, using the `FULLTEXT` index
    /// (`fts_match`) for text search queries.
    pub fn query_logs(&self, query_str: &str) -> Result<Value, String> {
        self.flush();
        self.inner.ensure_schema()?;
        let params = parse_query_params(query_str);
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 200);
        let window_secs = params
            .get("window_secs")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(3600)
            .clamp(60, 86_400);
        let service = params
            .get("service")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let sev = params
            .get("severity")
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty());
        let trace_id = params
            .get("trace_id")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let q = params.get("q").map(|s| s.trim()).filter(|s| !s.is_empty());

        let cutoff_ns = now_unix_ns().saturating_sub(window_secs.saturating_mul(1_000_000_000));
        let mut conds = vec![format!("timestamp_ns >= {cutoff_ns}")];
        if let Some(svc) = service {
            conds.push(format!("service = '{}'", sql_escape(svc)));
        }
        if let Some(s) = sev {
            conds.push(format!("severity_text = '{}'", sql_escape(&s)));
        }
        if let Some(tid) = trace_id {
            conds.push(format!("trace_id = '{}'", sql_escape(tid)));
        }
        if let Some(term) = q {
            let esc = sql_escape(term);
            let is_hex_tid = term.len() >= 16 && term.bytes().all(|b| b.is_ascii_hexdigit());
            if is_hex_tid {
                conds.push(format!("(trace_id = '{esc}' OR fts_match('{esc}'))"));
            } else {
                conds.push(format!("fts_match('{esc}')"));
            }
        }
        let res = self.inner.pool.query(&format!(
            "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, span_id, body, attributes_json \
             FROM otel_logs WHERE {} ORDER BY timestamp_ns DESC, id DESC LIMIT {limit}",
            conds.join(" AND ")
        ))?;

        let logs: Vec<Value> = res
            .rows
            .iter()
            .map(|r| {
                let ts_ms = (r.get_i64("timestamp_ns").unwrap_or(0) / 1_000_000).max(0) as u64;
                let sev_text = r.get_str("severity_text").unwrap_or("INFO");
                let attrs: Value = r
                    .get_str("attributes_json")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "timestamp_ms": ts_ms,
                    "service": r.get_str("service").unwrap_or("rizzdb-demo-shop"),
                    "severity_num": r.get_i64("severity_num").unwrap_or(9),
                    "severity_text": sev_text,
                    "severity": sev_text,
                    "trace_id": r.get_str("trace_id").unwrap_or(""),
                    "span_id": r.get_str("span_id").unwrap_or(""),
                    "body": r.get_str("body").unwrap_or(""),
                    "attributes": attrs,
                })
            })
            .collect();
        Ok(json!({
            "logs": logs,
            "total": logs.len(),
            "has_more": false,
            "next_cursor": null,
        }))
    }

    /// Queries `/api/otel/metrics` from `otel_metrics` over `pgwire`.
    pub fn query_metrics(&self, query_str: &str) -> Result<Value, String> {
        self.flush();
        self.inner.ensure_schema()?;
        let params = parse_query_params(query_str);
        let window_secs = params
            .get("window_secs")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(3600)
            .clamp(60, 86_400);
        let name = params
            .get("name")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let service = params
            .get("service")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(200)
            .clamp(1, 1000);

        let cutoff_ns = now_unix_ns().saturating_sub(window_secs.saturating_mul(1_000_000_000));
        let mut conds = vec![format!("timestamp_ns >= {cutoff_ns}")];
        if let Some(n) = name {
            conds.push(format!("name = '{}'", sql_escape(n)));
        }
        if let Some(svc) = service {
            conds.push(format!("service = '{}'", sql_escape(svc)));
        }
        let res = self.inner.pool.query(&format!(
            "SELECT id, timestamp_ns, service, name, metric_type, unit, value_f64, count, attributes_json \
             FROM otel_metrics WHERE {} ORDER BY timestamp_ns DESC, id DESC LIMIT {limit}",
            conds.join(" AND ")
        ))?;
        let points: Vec<Value> = res
            .rows
            .iter()
            .map(|r| {
                let ts_ms = (r.get_i64("timestamp_ns").unwrap_or(0) / 1_000_000).max(0) as u64;
                let attrs: Value = r
                    .get_str("attributes_json")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                json!({
                    "id": r.get_i64("id").unwrap_or(0),
                    "timestamp_ms": ts_ms,
                    "service": r.get_str("service").unwrap_or(""),
                    "name": r.get_str("name").unwrap_or(""),
                    "metric_type": r.get_str("metric_type").unwrap_or(""),
                    "unit": r.get_str("unit").unwrap_or(""),
                    "value": r.get_f64("value_f64").unwrap_or(0.0),
                    "count": r.get_i64("count").unwrap_or(1),
                    "attributes": attrs,
                })
            })
            .collect();
        Ok(json!({
            "metrics": points,
            "total": points.len(),
        }))
    }
}

impl Drop for PgOtelStore {
    fn drop(&mut self) {
        let _ = self.tx.send(WriterMsg::Shutdown);
        if let Some(h) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

/// Current wall-clock time in Unix nanoseconds.
pub fn now_unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn parse_query_params(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn json_str(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).unwrap_or("")
}

fn json_i64(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn json_f64(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    v.as_f64()
        .or_else(|| v.as_i64().map(|i| i as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn extract_any_value(v: Option<&Value>) -> Value {
    let Some(obj) = v.and_then(Value::as_object) else {
        return v.cloned().unwrap_or(Value::Null);
    };
    if let Some(s) = obj.get("stringValue").and_then(Value::as_str) {
        return Value::String(s.to_owned());
    }
    if let Some(i) = json_i64(obj.get("intValue")) {
        return json!(i);
    }
    if let Some(f) = json_f64(obj.get("doubleValue")) {
        return json!(f);
    }
    if let Some(b) = obj.get("boolValue").and_then(Value::as_bool) {
        return Value::Bool(b);
    }
    Value::Null
}

fn extract_any_value_text(v: Option<&Value>) -> String {
    match extract_any_value(v) {
        Value::String(s) => s,
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse_otlp_attributes(v: Option<&Value>) -> Map<String, Value> {
    let mut map = Map::new();
    let Some(arr) = v.and_then(Value::as_array) else {
        return map;
    };
    for item in arr {
        if let Some(key) = item.get("key").and_then(Value::as_str) {
            let val = extract_any_value(item.get("value"));
            if !val.is_null() {
                map.insert(key.to_owned(), val);
            }
        }
    }
    map
}

fn extract_service_name(resource: Option<&Value>) -> String {
    let attrs = parse_otlp_attributes(resource.and_then(|r| r.get("attributes")));
    attrs
        .get("service.name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-service")
        .to_owned()
}

fn attr_str(attrs: &Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = attrs.get(*k).and_then(Value::as_str) {
            return s.to_owned();
        }
    }
    String::new()
}

fn attr_i64(attrs: &Map<String, Value>, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(i) = attrs.get(*k).and_then(Value::as_i64) {
            return i;
        }
    }
    0
}

fn normalize_severity(raw: &str, sev_num: i32) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "TRACE" => "TRACE",
        "DEBUG" => "DEBUG",
        "INFO" => "INFO",
        "WARN" | "WARNING" => "WARN",
        "ERROR" => "ERROR",
        "FATAL" => "FATAL",
        _ => match sev_num {
            1..=4 => "TRACE",
            5..=8 => "DEBUG",
            9..=12 => "INFO",
            13..=16 => "WARN",
            17..=20 => "ERROR",
            21..=24 => "FATAL",
            _ => "INFO",
        },
    }
}

/// Clamps an untrusted OTLP Unix-nanosecond timestamp to at most `now_ns + MAX_OTLP_FUTURE_SKEW_NS`
/// (and substitutes `now_ns` when missing or non-positive) so far-future payloads cannot evade
/// TTL retention cleanup.
fn clamp_otlp_timestamp_ns(raw: Option<i64>, now_ns: i64) -> i64 {
    let max_allowed = now_ns.saturating_add(MAX_OTLP_FUTURE_SKEW_NS);
    match raw {
        Some(ts) if ts > 0 => ts.min(max_allowed),
        _ => now_ns,
    }
}

/// Clamps an untrusted OTLP span `endTimeUnixNano` relative to the already-clamped `start_ns` and
/// `now_ns`, keeping duration non-negative and bounded within `MAX_OTLP_SPAN_DURATION_NS`.
fn clamp_otlp_end_ns(raw_end: Option<i64>, start_ns: i64, now_ns: i64) -> i64 {
    let max_allowed = now_ns.saturating_add(MAX_OTLP_FUTURE_SKEW_NS);
    let max_end = start_ns
        .saturating_add(MAX_OTLP_SPAN_DURATION_NS)
        .min(max_allowed);
    match raw_end {
        Some(ts) if ts > 0 => ts.clamp(start_ns, max_end),
        _ => start_ns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otlp_timestamp_clamping_blocks_far_future_ttl_bypass() {
        let now = 1_750_000_000_000_000_000i64;
        let max_allowed = now + MAX_OTLP_FUTURE_SKEW_NS;

        // Missing or non-positive timestamps fall back to server time.
        assert_eq!(clamp_otlp_timestamp_ns(None, now), now);
        assert_eq!(clamp_otlp_timestamp_ns(Some(0), now), now);
        assert_eq!(clamp_otlp_timestamp_ns(Some(-123), now), now);

        // Historical and within-skew timestamps are preserved.
        let one_hour_ago = now - 3_600 * 1_000_000_000;
        assert_eq!(
            clamp_otlp_timestamp_ns(Some(one_hour_ago), now),
            one_hour_ago
        );
        let small_skew = now + 60 * 1_000_000_000;
        assert_eq!(clamp_otlp_timestamp_ns(Some(small_skew), now), small_skew);

        // Year-2262 (i64::MAX) and far-future timestamps clamp to now + 5m.
        assert_eq!(clamp_otlp_timestamp_ns(Some(i64::MAX), now), max_allowed);
        assert_eq!(
            clamp_otlp_timestamp_ns(Some(now + 365 * 86_400 * 1_000_000_000), now),
            max_allowed
        );

        // Span end timestamp stays >= start_ns and <= min(now + 5m, start_ns + 24h).
        assert_eq!(clamp_otlp_end_ns(None, one_hour_ago, now), one_hour_ago);
        assert_eq!(
            clamp_otlp_end_ns(Some(one_hour_ago - 10), one_hour_ago, now),
            one_hour_ago
        );
        assert_eq!(clamp_otlp_end_ns(Some(i64::MAX), now, now), max_allowed);
    }
}
