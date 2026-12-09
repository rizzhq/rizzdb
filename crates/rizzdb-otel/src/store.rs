//! RizzDB-backed OpenTelemetry store: OTLP/HTTP JSON ingest (`v1/traces`, `v1/logs`, `v1/metrics`),
//! TTL retention enforcement, and real-time analytical queries (overview rollups, trace waterfall,
//! structured log explorer, and time-bucketed metrics explorer).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rizzdb::{Database, Durability, PreparedStatement, Result, Value};
use serde_json::{Map, json};

use crate::schema::ensure_schema;
use crate::system::{SystemCollector, SystemSnapshot};

/// Configuration for [`OtelStore`].
#[derive(Clone, Debug)]
pub struct OtelConfig {
    /// Default retention window in seconds (`0` disables automatic background retention).
    pub retention_secs: u64,
    /// Maximum rows scanned per overview/metrics rollup query to keep UI latency bounded.
    pub max_scan_rows: usize,
    /// Optional database directory path used for disk free-space (`statvfs`) and DB file-footprint
    /// reporting in `/api/otel/overview` (ADR-0047).
    pub data_dir: Option<PathBuf>,
    /// Optional database startup/open latency in milliseconds reported under `system.open_ms`.
    pub open_ms: Option<f64>,
    /// Commit durability mode for OTLP ingest batches (`Durability::Async` by default for
    /// high-throughput telemetry streams; set `Durability::Sync` for per-batch `fdatasync`).
    pub durability: Durability,
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            retention_secs: 24 * 3600,
            max_scan_rows: 50_000,
            data_dir: None,
            open_ms: None,
            durability: Durability::Async,
        }
    }
}

/// Counts of telemetry records ingested by one or more OTLP calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Number of spans inserted into `otel_spans`.
    pub spans: usize,
    /// Number of log records inserted into `otel_logs`.
    pub logs: usize,
    /// Number of metric data points inserted into `otel_metrics`.
    pub metrics: usize,
}

/// Summary returned by [`OtelStore::enforce_retention`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Cutoff timestamp in Unix nanoseconds (rows strictly older than this were deleted).
    pub cutoff_ns: i64,
    /// Spans deleted.
    pub deleted_spans: u64,
    /// Logs deleted.
    pub deleted_logs: u64,
    /// Metric points deleted.
    pub deleted_metrics: u64,
}

/// Filter criteria for [`OtelStore::list_traces`].
#[derive(Clone, Debug, Default)]
pub struct TraceFilter {
    /// Optional exact service name filter.
    pub service: Option<String>,
    /// Optional substring filter on route/name/statement.
    pub query: Option<String>,
    /// Optional status filter: `"error"` or `"ok"`.
    pub status: Option<String>,
    /// Optional minimum trace duration in milliseconds.
    pub min_ms: Option<f64>,
    /// Lookback window in seconds (`0` = all time).
    pub window_secs: i64,
    /// Optional forward keyset cursor (`"{start_ns}_{trace_id}"`).
    pub after: Option<String>,
    /// Optional backward keyset cursor (`"{start_ns}_{trace_id}"`).
    pub before: Option<String>,
    /// Maximum traces returned (default 50, capped at 500).
    pub limit: usize,
}

/// Filter criteria for [`OtelStore::query_logs`].
#[derive(Clone, Debug, Default)]
pub struct LogFilter {
    /// Optional exact service name filter.
    pub service: Option<String>,
    /// Optional severity filter (`"INFO"`, `"WARN"`, `"WARNING"`, `"ERROR"`, `"DEBUG"`).
    pub severity: Option<String>,
    /// Optional exact `trace_id` filter.
    pub trace_id: Option<String>,
    /// Optional full-text / substring filter over log body and attributes.
    pub query: Option<String>,
    /// Lookback window in seconds (`0` = all time).
    pub window_secs: i64,
    /// Optional forward keyset cursor (`"{timestamp_ns}_{id}"`).
    pub after: Option<String>,
    /// Optional backward keyset cursor (`"{timestamp_ns}_{id}"`).
    pub before: Option<String>,
    /// Maximum log records returned (default 100, capped at 500).
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OtelCursor<T> {
    First,
    After(T),
    Before(T),
}

fn parse_trace_cursor(after: Option<&str>, before: Option<&str>) -> OtelCursor<(i64, String)> {
    let parse = |s: &str| -> Option<(i64, String)> {
        let (ns, tid) = s.trim().split_once('_')?;
        let ns = ns.parse::<i64>().ok()?;
        if tid.is_empty() {
            return None;
        }
        Some((ns, tid.to_owned()))
    };
    if let Some(v) = after.and_then(parse) {
        OtelCursor::After(v)
    } else if let Some(v) = before.and_then(parse) {
        OtelCursor::Before(v)
    } else {
        OtelCursor::First
    }
}

fn parse_log_cursor(after: Option<&str>, before: Option<&str>) -> OtelCursor<(i64, i64)> {
    let parse = |s: &str| -> Option<(i64, i64)> {
        let (ts, id) = s.trim().split_once('_')?;
        Some((ts.parse::<i64>().ok()?, id.parse::<i64>().ok()?))
    };
    if let Some(v) = after.and_then(parse) {
        OtelCursor::After(v)
    } else if let Some(v) = before.and_then(parse) {
        OtelCursor::Before(v)
    } else {
        OtelCursor::First
    }
}

/// Returns the current wall-clock Unix timestamp in nanoseconds.
// Wall-clock telemetry timestamps sit outside deterministic storage simulation (ADR-0011).
#[allow(clippy::disallowed_methods)]
#[must_use]
pub fn now_unix_ns() -> i64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    i64::try_from(nanos).unwrap_or(i64::MAX)
}

const LAT_BIN_COUNT: usize = 24;
const LAT_EDGES_US: [i64; LAT_BIN_COUNT - 1] = [
    100, 200, 350, 600, 1_000, 1_600, 2_500, 4_000, 6_500, 10_000, 16_000, 25_000, 40_000, 65_000,
    100_000, 160_000, 260_000, 420_000, 700_000, 1_200_000, 2_000_000, 4_000_000, 10_000_000,
];

fn lat_bin_case_sql() -> String {
    use std::fmt::Write as _;
    let mut sql = String::from("CASE");
    for (i, edge) in LAT_EDGES_US.iter().enumerate() {
        let _ = write!(sql, " WHEN duration_us < {edge} THEN {i}");
    }
    let _ = write!(sql, " ELSE {} END", LAT_BIN_COUNT - 1);
    sql
}

#[derive(Clone, Copy, Debug)]
struct LatBin {
    count: u64,
    min_us: i64,
    max_us: i64,
}

impl Default for LatBin {
    fn default() -> Self {
        Self {
            count: 0,
            min_us: i64::MAX,
            max_us: i64::MIN,
        }
    }
}

impl LatBin {
    fn merge(&mut self, count: u64, min_us: i64, max_us: i64) {
        if count == 0 {
            return;
        }
        self.count += count;
        self.min_us = self.min_us.min(min_us);
        self.max_us = self.max_us.max(max_us);
    }
}

#[derive(Clone, Debug)]
struct LatHist {
    bins: [LatBin; LAT_BIN_COUNT],
    total: u64,
}

impl Default for LatHist {
    fn default() -> Self {
        Self {
            bins: [LatBin::default(); LAT_BIN_COUNT],
            total: 0,
        }
    }
}

impl LatHist {
    fn add_bin(&mut self, idx: usize, count: u64, min_us: i64, max_us: i64) {
        if count == 0 {
            return;
        }
        let b = idx.min(LAT_BIN_COUNT - 1);
        self.bins[b].merge(count, min_us, max_us);
        self.total += count;
    }

    #[allow(clippy::cast_precision_loss)]
    fn percentile_ms(&self, p: f64) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let target = (p / 100.0) * (self.total - 1) as f64;
        let mut seen = 0u64;
        for bin in &self.bins {
            if bin.count == 0 {
                continue;
            }
            if (seen + bin.count) as f64 > target {
                if bin.count == 1 || bin.min_us >= bin.max_us {
                    return bin.min_us as f64 / 1_000.0;
                }
                let offset = (target - seen as f64).clamp(0.0, (bin.count - 1) as f64);
                let frac = offset / (bin.count - 1) as f64;
                let us = bin.min_us as f64 + frac * (bin.max_us - bin.min_us) as f64;
                return us / 1_000.0;
            }
            seen += bin.count;
        }
        0.0
    }
}

struct RollupStmts {
    ov_services_all: PreparedStatement,
    ov_services_svc: PreparedStatement,
    ov_buckets_http_all: PreparedStatement,
    ov_buckets_http_svc: PreparedStatement,
    ov_routes_http_all: PreparedStatement,
    ov_routes_http_svc: PreparedStatement,
    ov_non_http_server_all: PreparedStatement,
    ov_non_http_server_svc: PreparedStatement,
    ov_non_http_root_all: PreparedStatement,
    ov_non_http_root_svc: PreparedStatement,
    ov_bucket_db_all: PreparedStatement,
    ov_bucket_db_svc: PreparedStatement,
    ov_logs_all: PreparedStatement,
    ov_logs_svc: PreparedStatement,
    ov_metrics_all: PreparedStatement,
    ov_metrics_svc: PreparedStatement,
    metrics_catalog: PreparedStatement,
    metrics_series_all: PreparedStatement,
    metrics_series_svc: PreparedStatement,
    metrics_latest_all: PreparedStatement,
    metrics_latest_svc: PreparedStatement,
}

impl RollupStmts {
    fn prepare(db: &Database) -> Result<Self> {
        let lb = lat_bin_case_sql();
        let err_sum = "SUM(CASE WHEN status_code = 2 OR http_status >= 500 THEN 1 ELSE 0 END)";
        let method_code = "CASE http_method WHEN 'GET' THEN 1 WHEN 'POST' THEN 2 WHEN 'PUT' THEN 3 \
                           WHEN 'PATCH' THEN 4 WHEN 'DELETE' THEN 5 WHEN 'HEAD' THEN 6 \
                           WHEN 'OPTIONS' THEN 7 ELSE 0 END";
        let ml_expr = format!("({method_code}) * 24 + ({lb})");
        let other_k = format!("((start_ns - $1) / $2) * 24 + ({lb})");

        Ok(Self {
            ov_services_all: db.prepare(
                "SELECT service, COUNT(*) AS spans, \
                        SUM(CASE WHEN http_route = '' AND kind = 2 THEN 1 ELSE 0 END) AS nh_srv_cnt \
                 FROM otel_spans WHERE start_ns >= $1 GROUP BY service",
            )?,
            ov_services_svc: db.prepare(
                "SELECT service, COUNT(*) AS spans, \
                        SUM(CASE WHEN http_route = '' AND kind = 2 THEN 1 ELSE 0 END) AS nh_srv_cnt \
                 FROM otel_spans WHERE start_ns >= $1 AND service = $2 GROUP BY service",
            )?,
            ov_buckets_http_all: db.prepare(&format!(
                "SELECT (start_ns - $1) / $2 AS b, {lb} AS lb, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND http_route > '' \
                 GROUP BY (start_ns - $1) / $2, {lb}"
            ))?,
            ov_buckets_http_svc: db.prepare(&format!(
                "SELECT (start_ns - $1) / $2 AS b, {lb} AS lb, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND service = $3 AND http_route > '' \
                 GROUP BY (start_ns - $1) / $2, {lb}"
            ))?,
            ov_routes_http_all: db.prepare(&format!(
                "SELECT http_route, {ml_expr} AS ml, \
                        COUNT(*) AS reqs, {err_sum} AS errs, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max, \
                        MIN(http_method) AS m \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND http_route > '' \
                 GROUP BY http_route, {ml_expr}"
            ))?,
            ov_routes_http_svc: db.prepare(&format!(
                "SELECT http_route, {ml_expr} AS ml, \
                        COUNT(*) AS reqs, {err_sum} AS errs, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max, \
                        MIN(http_method) AS m \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND service = $2 AND http_route > '' \
                 GROUP BY http_route, {ml_expr}"
            ))?,
            ov_non_http_server_all: db.prepare(&format!(
                "SELECT name, {other_k} AS k, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND http_route = '' AND kind = 2 \
                 GROUP BY name, {other_k}"
            ))?,
            ov_non_http_server_svc: db.prepare(&format!(
                "SELECT name, {other_k} AS k, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND service = $3 AND http_route = '' AND kind = 2 \
                 GROUP BY name, {other_k}"
            ))?,
            ov_non_http_root_all: db.prepare(&format!(
                "SELECT name, {other_k} AS k, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND http_route = '' AND kind != 2 AND parent_span_id = '' \
                 GROUP BY name, {other_k}"
            ))?,
            ov_non_http_root_svc: db.prepare(&format!(
                "SELECT name, {other_k} AS k, \
                        COUNT(*) AS reqs, {err_sum} AS errs, SUM(duration_us) AS dur_sum, \
                        MIN(duration_us) AS dur_min, MAX(duration_us) AS dur_max \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND service = $3 AND http_route = '' AND kind != 2 AND parent_span_id = '' \
                 GROUP BY name, {other_k}"
            ))?,
            ov_bucket_db_all: db.prepare(
                "SELECT (start_ns - $1) / $2 AS b, COUNT(*) AS db_cnt, SUM(duration_us) AS db_dur_us \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND name LIKE 'rizzdb.%' \
                 GROUP BY (start_ns - $1) / $2",
            )?,
            ov_bucket_db_svc: db.prepare(
                "SELECT (start_ns - $1) / $2 AS b, COUNT(*) AS db_cnt, SUM(duration_us) AS db_dur_us \
                 FROM otel_spans \
                 WHERE start_ns >= $1 AND service = $3 AND name LIKE 'rizzdb.%' \
                 GROUP BY (start_ns - $1) / $2",
            )?,
            ov_logs_all: db.prepare(
                "SELECT COUNT(*) AS total, \
                        SUM(CASE WHEN severity_num >= 17 THEN 1 ELSE 0 END) AS errs \
                 FROM otel_logs WHERE timestamp_ns >= $1",
            )?,
            ov_logs_svc: db.prepare(
                "SELECT COUNT(*) AS total, \
                        SUM(CASE WHEN severity_num >= 17 THEN 1 ELSE 0 END) AS errs \
                 FROM otel_logs WHERE timestamp_ns >= $1 AND service = $2",
            )?,
            ov_metrics_all: db.prepare(
                "SELECT COUNT(*) AS c FROM otel_metrics WHERE timestamp_ns >= $1",
            )?,
            ov_metrics_svc: db.prepare(
                "SELECT COUNT(*) AS c FROM otel_metrics WHERE timestamp_ns >= $1 AND service = $2",
            )?,
            metrics_catalog: db.prepare(
                "SELECT name, metric_type, unit, service, COUNT(*) AS pts \
                 FROM otel_metrics \
                 WHERE timestamp_ns >= $1 \
                 GROUP BY name, metric_type, unit, service",
            )?,
            metrics_series_all: db.prepare(
                "SELECT (timestamp_ns - $1) / $2 AS b, COUNT(*) AS cnt, \
                        MIN(value_f64) AS mn, MAX(value_f64) AS mx, SUM(value_f64) AS sm \
                 FROM otel_metrics \
                 WHERE name = $3 AND timestamp_ns >= $1 \
                 GROUP BY (timestamp_ns - $1) / $2",
            )?,
            metrics_series_svc: db.prepare(
                "SELECT (timestamp_ns - $1) / $2 AS b, COUNT(*) AS cnt, \
                        MIN(value_f64) AS mn, MAX(value_f64) AS mx, SUM(value_f64) AS sm \
                 FROM otel_metrics \
                 WHERE name = $3 AND timestamp_ns >= $1 AND service = $4 \
                 GROUP BY (timestamp_ns - $1) / $2",
            )?,
            metrics_latest_all: db.prepare(
                "SELECT timestamp_ns, value_f64 FROM otel_metrics \
                 WHERE name = $1 AND timestamp_ns >= $2 \
                 ORDER BY timestamp_ns DESC LIMIT 1",
            )?,
            metrics_latest_svc: db.prepare(
                "SELECT timestamp_ns, value_f64 FROM otel_metrics \
                 WHERE name = $1 AND timestamp_ns >= $2 AND service = $3 \
                 ORDER BY timestamp_ns DESC LIMIT 1",
            )?,
        })
    }
}

/// OpenTelemetry observability store backed by column-primary RizzDB tables.
pub struct OtelStore {
    db: Arc<Database>,
    config: OtelConfig,
    system: SystemCollector,
    next_span_id: AtomicI64,
    next_log_id: AtomicI64,
    next_metric_id: AtomicI64,
    rollups: RollupStmts,
}

impl OtelStore {
    /// Ensures the column-primary OTel schema and secondary indexes exist on `db` and
    /// initializes monotonic row IDs above any existing persisted rows.
    ///
    /// # Errors
    ///
    /// Returns any schema creation or query error from RizzDB.
    pub fn new(db: Arc<Database>, config: OtelConfig) -> Result<Self> {
        ensure_schema(&db)?;
        let max_span = max_table_id(&db, "otel_spans")?;
        let max_log = max_table_id(&db, "otel_logs")?;
        let max_metric = max_table_id(&db, "otel_metrics")?;
        let rollups = RollupStmts::prepare(&db)?;

        let system = SystemCollector::new(config.data_dir.clone(), config.open_ms);
        Ok(Self {
            db,
            config,
            system,
            next_span_id: AtomicI64::new(max_span + 1),
            next_log_id: AtomicI64::new(max_log + 1),
            next_metric_id: AtomicI64::new(max_metric + 1),
            rollups,
        })
    }

    /// Underlying RizzDB [`Database`] handle.
    #[must_use]
    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    /// Store configuration.
    #[must_use]
    pub fn config(&self) -> &OtelConfig {
        &self.config
    }

    /// Captures a live host/container resource snapshot (CPU, memory, disk, process).
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn system_snapshot(&self) -> SystemSnapshot {
        let m = self.db.metrics();
        let bc = &m.engine.block_cache;
        let total = bc.hits + bc.misses;
        let hit_pct = if total == 0 {
            100.0
        } else {
            (bc.hits as f64 / total as f64) * 100.0
        };
        self.system.snapshot(hit_pct)
    }

    /// Ingests an OTLP/HTTP JSON `ExportTraceServiceRequest` (`{"resourceSpans": [...]}`).
    ///
    /// # Errors
    ///
    /// Returns any RizzDB write error.
    pub fn ingest_traces_json(&self, payload: &serde_json::Value) -> Result<usize> {
        let Some(resource_spans) = payload
            .get("resourceSpans")
            .and_then(serde_json::Value::as_array)
        else {
            return Ok(0);
        };
        let empty_str = Value::text("");
        let empty_json = Value::text("{}");
        let mut attrs_buf = String::with_capacity(256);
        let mut rows_to_insert = Vec::new();
        for rs in resource_spans {
            let service_val = Value::text(&extract_service_name(rs.get("resource")));
            let Some(scope_spans) = rs.get("scopeSpans").and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for ss in scope_spans {
                let Some(spans) = ss.get("spans").and_then(serde_json::Value::as_array) else {
                    continue;
                };
                rows_to_insert.reserve(spans.len());
                for sp in spans {
                    let trace_id = json_str_ref(sp.get("traceId"));
                    let span_id = json_str_ref(sp.get("spanId"));
                    if trace_id.is_empty() || span_id.is_empty() {
                        continue;
                    }
                    let parent_span_id = json_str_ref(sp.get("parentSpanId"));
                    let name = json_str_ref(sp.get("name"));
                    let kind = json_i64(sp.get("kind")).unwrap_or(0);
                    let start_ns =
                        json_i64(sp.get("startTimeUnixNano")).unwrap_or_else(now_unix_ns);
                    let end_ns = json_i64(sp.get("endTimeUnixNano")).unwrap_or(start_ns);
                    let duration_us = end_ns.saturating_sub(start_ns) / 1_000;
                    let status_code = sp
                        .get("status")
                        .and_then(|s| json_i64(s.get("code")))
                        .unwrap_or(0);

                    let mut hm: &str = "";
                    let mut hm_prio: u8 = u8::MAX;
                    let mut hr: &str = "";
                    let mut hr_prio: u8 = u8::MAX;
                    let mut hs: i64 = 0;
                    let mut hs_prio: u8 = u8::MAX;
                    let mut ds: &str = "";
                    let mut dp: &str = "";
                    let mut dp_prio: u8 = u8::MAX;

                    let attrs_json_val = match sp
                        .get("attributes")
                        .and_then(serde_json::Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        None => empty_json.clone(),
                        Some(arr) => {
                            format_otlp_attributes_into(arr, &mut attrs_buf, |key, v| match key {
                                "http.request.method" if hm_prio > 0 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        hm = s;
                                        hm_prio = 0;
                                    }
                                }
                                "http.method" if hm_prio > 1 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        hm = s;
                                        hm_prio = 1;
                                    }
                                }
                                "http.route" if hr_prio > 0 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        hr = s;
                                        hr_prio = 0;
                                    }
                                }
                                "url.path" if hr_prio > 1 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        hr = s;
                                        hr_prio = 1;
                                    }
                                }
                                "http.target" if hr_prio > 2 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        hr = s;
                                        hr_prio = 2;
                                    }
                                }
                                "http.response.status_code" if hs_prio > 0 => {
                                    if let Some(i) = otlp_i64(v) {
                                        hs = i;
                                        hs_prio = 0;
                                    }
                                }
                                "http.status_code" if hs_prio > 1 => {
                                    if let Some(i) = otlp_i64(v) {
                                        hs = i;
                                        hs_prio = 1;
                                    }
                                }
                                "db.statement" => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        ds = s;
                                    }
                                }
                                "db.rizzdb.plan" if dp_prio > 0 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        dp = s;
                                        dp_prio = 0;
                                    }
                                }
                                "rizzdb.plan" if dp_prio > 1 => {
                                    if let Some(s) = otlp_str_ref(v) {
                                        dp = s;
                                        dp_prio = 1;
                                    }
                                }
                                _ => {}
                            });
                            Value::text(&attrs_buf)
                        }
                    };
                    let http_status = hs;
                    let effective_status = if status_code == 2 || http_status >= 500 {
                        2
                    } else if status_code == 1 || (200..400).contains(&http_status) {
                        1
                    } else {
                        status_code
                    };

                    let id = self.next_span_id.fetch_add(1, Ordering::Relaxed);
                    rows_to_insert.push(vec![
                        Value::Int64(id),
                        Value::text(trace_id),
                        Value::text(span_id),
                        text_or_shared(parent_span_id, &empty_str),
                        service_val.clone(),
                        text_or_shared(name, &empty_str),
                        Value::Int64(kind),
                        Value::Int64(start_ns),
                        Value::Int64(end_ns),
                        Value::Int64(duration_us),
                        Value::Int64(effective_status),
                        text_or_shared(hm, &empty_str),
                        text_or_shared(hr, &empty_str),
                        Value::Int64(http_status),
                        text_or_shared(ds, &empty_str),
                        text_or_shared(dp, &empty_str),
                        attrs_json_val,
                    ]);
                }
            }
        }
        if rows_to_insert.is_empty() {
            return Ok(0);
        }
        self.db
            .insert_rows_with_durability("otel_spans", rows_to_insert, self.config.durability)
    }

    /// Ingests an OTLP/HTTP JSON `ExportLogsServiceRequest` (`{"resourceLogs": [...]}`).
    ///
    /// # Errors
    ///
    /// Returns any RizzDB write error.
    pub fn ingest_logs_json(&self, payload: &serde_json::Value) -> Result<usize> {
        let Some(resource_logs) = payload
            .get("resourceLogs")
            .and_then(serde_json::Value::as_array)
        else {
            return Ok(0);
        };
        let empty_str = Value::text("");
        let empty_json = Value::text("{}");
        let sev_vals = [
            Value::text("TRACE"),
            Value::text("DEBUG"),
            Value::text("INFO"),
            Value::text("WARN"),
            Value::text("ERROR"),
            Value::text("FATAL"),
        ];
        let mut attrs_buf = String::with_capacity(128);
        let mut last_attrs: Option<Value> = None;
        let mut rows_to_insert = Vec::new();
        for rl in resource_logs {
            let service_val = Value::text(&extract_service_name(rl.get("resource")));
            let Some(scope_logs) = rl.get("scopeLogs").and_then(serde_json::Value::as_array) else {
                continue;
            };
            for sl in scope_logs {
                let Some(records) = sl.get("logRecords").and_then(serde_json::Value::as_array)
                else {
                    continue;
                };
                rows_to_insert.reserve(records.len());
                for rec in records {
                    let ts_ns = json_i64(rec.get("timeUnixNano"))
                        .or_else(|| json_i64(rec.get("observedTimeUnixNano")))
                        .unwrap_or_else(now_unix_ns);
                    let sev_num = json_i64(rec.get("severityNumber")).unwrap_or(9);
                    let raw_sev_text = json_str_ref(rec.get("severityText"));
                    let sev_val = match normalize_severity(raw_sev_text, sev_num) {
                        "TRACE" => sev_vals[0].clone(),
                        "DEBUG" => sev_vals[1].clone(),
                        "INFO" => sev_vals[2].clone(),
                        "WARN" => sev_vals[3].clone(),
                        "ERROR" => sev_vals[4].clone(),
                        "FATAL" => sev_vals[5].clone(),
                        other => Value::text(other),
                    };
                    let trace_id = json_str_ref(rec.get("traceId"));
                    let span_id = json_str_ref(rec.get("spanId"));
                    let body = extract_any_value_text(rec.get("body"));
                    let attrs_val = match rec
                        .get("attributes")
                        .and_then(serde_json::Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        None => empty_json.clone(),
                        Some(arr) => {
                            format_otlp_attributes_into(arr, &mut attrs_buf, |_, _| {});
                            match &last_attrs {
                                Some(Value::Text(prev)) if prev.as_ref() == attrs_buf.as_str() => {
                                    Value::Text(Arc::clone(prev))
                                }
                                _ => {
                                    let v = Value::text(&attrs_buf);
                                    last_attrs = Some(v.clone());
                                    v
                                }
                            }
                        }
                    };

                    let id = self.next_log_id.fetch_add(1, Ordering::Relaxed);
                    rows_to_insert.push(vec![
                        Value::Int64(id),
                        Value::Int64(ts_ns),
                        service_val.clone(),
                        Value::Int64(sev_num),
                        sev_val,
                        text_or_shared(trace_id, &empty_str),
                        text_or_shared(span_id, &empty_str),
                        text_or_shared(&body, &empty_str),
                        attrs_val,
                    ]);
                }
            }
        }
        if rows_to_insert.is_empty() {
            return Ok(0);
        }
        self.db
            .insert_rows_with_durability("otel_logs", rows_to_insert, self.config.durability)
    }

    /// Ingests an OTLP/HTTP JSON `ExportMetricsServiceRequest` (`{"resourceMetrics": [...]}`).
    ///
    /// Supports `gauge`, `sum`, and `histogram` metric types.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB write error.
    pub fn ingest_metrics_json(&self, payload: &serde_json::Value) -> Result<usize> {
        let Some(resource_metrics) = payload
            .get("resourceMetrics")
            .and_then(serde_json::Value::as_array)
        else {
            return Ok(0);
        };
        let empty_str = Value::text("");
        let empty_json = Value::text("{}");
        let gauge_type = Value::text("gauge");
        let sum_type = Value::text("sum");
        let hist_type = Value::text("histogram");
        let mut rows_to_insert = Vec::new();
        for rm in resource_metrics {
            let service_val = Value::text(&extract_service_name(rm.get("resource")));
            let Some(scope_metrics) = rm.get("scopeMetrics").and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for sm in scope_metrics {
                let Some(metrics) = sm.get("metrics").and_then(serde_json::Value::as_array) else {
                    continue;
                };
                for m in metrics {
                    let name = json_str_ref(m.get("name"));
                    if name.is_empty() {
                        continue;
                    }
                    let name_val = Value::text(name);
                    let unit_val = text_or_shared(json_str_ref(m.get("unit")), &empty_str);
                    if let Some(gauge) = m.get("gauge") {
                        collect_number_points(
                            &self.next_metric_id,
                            &service_val,
                            &name_val,
                            &gauge_type,
                            &unit_val,
                            &empty_json,
                            gauge.get("dataPoints"),
                            &mut rows_to_insert,
                        );
                    }
                    if let Some(sum) = m.get("sum") {
                        collect_number_points(
                            &self.next_metric_id,
                            &service_val,
                            &name_val,
                            &sum_type,
                            &unit_val,
                            &empty_json,
                            sum.get("dataPoints"),
                            &mut rows_to_insert,
                        );
                    }
                    if let Some(hist) = m.get("histogram")
                        && let Some(dps) =
                            hist.get("dataPoints").and_then(serde_json::Value::as_array)
                    {
                        rows_to_insert.reserve(dps.len());
                        for dp in dps {
                            let ts_ns =
                                json_i64(dp.get("timeUnixNano")).unwrap_or_else(now_unix_ns);
                            let count = json_i64(dp.get("count")).unwrap_or(1).max(1);
                            #[allow(clippy::cast_precision_loss)]
                            let sum_val = json_f64(dp.get("sum")).unwrap_or(0.0);
                            #[allow(clippy::cast_precision_loss)]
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
                            let attrs_json = serde_json::Value::Object(attrs).to_string();
                            let id = self.next_metric_id.fetch_add(1, Ordering::Relaxed);
                            rows_to_insert.push(vec![
                                Value::Int64(id),
                                Value::Int64(ts_ns),
                                service_val.clone(),
                                name_val.clone(),
                                hist_type.clone(),
                                unit_val.clone(),
                                Value::float(avg_val),
                                Value::Int64(count),
                                Value::text(&attrs_json),
                            ]);
                        }
                    }
                }
            }
        }
        if rows_to_insert.is_empty() {
            return Ok(0);
        }
        self.db
            .insert_rows_with_durability("otel_metrics", rows_to_insert, self.config.durability)
    }

    /// Deletes telemetry rows older than `cutoff_ns` across `otel_spans`, `otel_logs`, and
    /// `otel_metrics`, then triggers a checkpoint so aged storage can be reclaimed.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB delete or checkpoint error.
    pub fn enforce_retention(&self, cutoff_ns: i64) -> Result<RetentionReport> {
        let del_spans_stmt = self
            .db
            .prepare("DELETE FROM otel_spans WHERE start_ns < $1")?;
        let del_logs_stmt = self
            .db
            .prepare("DELETE FROM otel_logs WHERE timestamp_ns < $1")?;
        let del_metrics_stmt = self
            .db
            .prepare("DELETE FROM otel_metrics WHERE timestamp_ns < $1")?;

        let mut conn = self.db.connect();
        conn.begin()?;
        let deleted_spans =
            match conn.execute_prepared(&del_spans_stmt, &[Value::Int64(cutoff_ns)])? {
                rizzdb::SqlResult::Affected(n) => n as u64,
                _ => 0,
            };
        let deleted_logs =
            match conn.execute_prepared(&del_logs_stmt, &[Value::Int64(cutoff_ns)])? {
                rizzdb::SqlResult::Affected(n) => n as u64,
                _ => 0,
            };
        let deleted_metrics =
            match conn.execute_prepared(&del_metrics_stmt, &[Value::Int64(cutoff_ns)])? {
                rizzdb::SqlResult::Affected(n) => n as u64,
                _ => 0,
            };
        conn.commit()?;

        self.db.checkpoint()?;
        Ok(RetentionReport {
            cutoff_ns,
            deleted_spans,
            deleted_logs,
            deleted_metrics,
        })
    }

    /// Computes the GCP Monitoring-style overview dashboard payload: KPI summary cards,
    /// time-bucketed latency (p50/p95/p99) & throughput series, per-route breakdown, and live
    /// RizzDB engine health metrics.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB query error.
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    pub fn overview(&self, window_secs: i64, service: Option<&str>) -> Result<serde_json::Value> {
        let now_ns = now_unix_ns();
        let effective_window = window_secs.clamp(60, 7 * 86_400);
        let bucket_span_secs: i64 = if effective_window <= 900 {
            60
        } else if effective_window <= 3_600 {
            120
        } else if effective_window <= 21_600 {
            900
        } else {
            3_600
        };
        let bucket_span_ns = i128::from(bucket_span_secs) * 1_000_000_000;
        let bucket_span_ns_i64 = i64::try_from(bucket_span_ns).unwrap_or(i64::MAX);
        let bucket_count = usize::try_from(
            ((effective_window + bucket_span_secs - 1) / bucket_span_secs).clamp(5, 36),
        )
        .unwrap_or(15);
        let aligned_end_ns = ((i128::from(now_ns) / bucket_span_ns) + 1) * bucket_span_ns;
        let since_ns = i64::try_from(aligned_end_ns - (bucket_count as i128) * bucket_span_ns)
            .unwrap_or(0)
            .max(0);

        let svc_filter = service.filter(|s| !s.is_empty());

        // Execute the independent SQL rollups concurrently across MVCC read connections so wall
        // latency is bounded by the single slowest 2-key DenseGroups scan rather than the sum of
        // all 6 rollups (outside deterministic storage simulation, ADR-0011).
        let run_bspan = |stmt_all: &PreparedStatement, stmt_svc: &PreparedStatement| {
            let mut conn = self.db.connect();
            if let Some(svc) = svc_filter {
                conn.query_prepared(
                    stmt_svc,
                    &[
                        Value::Int64(since_ns),
                        Value::Int64(bucket_span_ns_i64),
                        Value::text(svc),
                    ],
                )
            } else {
                conn.query_prepared(
                    stmt_all,
                    &[Value::Int64(since_ns), Value::Int64(bucket_span_ns_i64)],
                )
            }
        };
        let run_since = |stmt_all: &PreparedStatement, stmt_svc: &PreparedStatement| {
            let mut conn = self.db.connect();
            if let Some(svc) = svc_filter {
                conn.query_prepared(stmt_svc, &[Value::Int64(since_ns), Value::text(svc)])
            } else {
                conn.query_prepared(stmt_all, &[Value::Int64(since_ns)])
            }
        };

        #[allow(clippy::disallowed_methods)]
        let (
            http_bucket_rows,
            http_route_rows,
            svc_rows,
            db_rows,
            nh_srv_rows,
            nh_root_rows,
            log_rows,
            metric_rows,
            engine_metrics,
            cache_hit_pct,
            sys_snap,
        ) = std::thread::scope(|s| -> Result<_> {
            // Worker thread: service/DB/non-HTTP/logs/metrics/system (~5.5 ms total).
            let worker = s.spawn(|| -> Result<_> {
                let svcs = run_since(&self.rollups.ov_services_all, &self.rollups.ov_services_svc)?;
                let mut has_nh_srv = false;
                for row in svcs.iter() {
                    if row.get_i64("nh_srv_cnt")?.unwrap_or(0) > 0 {
                        has_nh_srv = true;
                        break;
                    }
                }
                let nh_srv = if has_nh_srv {
                    Some(run_bspan(
                        &self.rollups.ov_non_http_server_all,
                        &self.rollups.ov_non_http_server_svc,
                    )?)
                } else {
                    None
                };
                let nh_root = run_bspan(
                    &self.rollups.ov_non_http_root_all,
                    &self.rollups.ov_non_http_root_svc,
                )?;
                let dbs = run_bspan(
                    &self.rollups.ov_bucket_db_all,
                    &self.rollups.ov_bucket_db_svc,
                )?;
                let logs = run_since(&self.rollups.ov_logs_all, &self.rollups.ov_logs_svc)?;
                let metrics =
                    run_since(&self.rollups.ov_metrics_all, &self.rollups.ov_metrics_svc)?;
                let engine_metrics = self.db.metrics();
                let bc = &engine_metrics.engine.block_cache;
                let cache_total = bc.hits + bc.misses;
                let cache_hit_pct = if cache_total == 0 {
                    100.0
                } else {
                    (bc.hits as f64 / cache_total as f64) * 100.0
                };
                let sys_snap = self.system.snapshot(cache_hit_pct);
                Ok((
                    svcs,
                    dbs,
                    nh_srv,
                    nh_root,
                    logs,
                    metrics,
                    engine_metrics,
                    cache_hit_pct,
                    sys_snap,
                ))
            });

            // Main thread: HTTP bucket histogram + HTTP per-route histogram (~5.0 ms total).
            let hb = run_bspan(
                &self.rollups.ov_buckets_http_all,
                &self.rollups.ov_buckets_http_svc,
            )?;
            let hr = run_since(
                &self.rollups.ov_routes_http_all,
                &self.rollups.ov_routes_http_svc,
            )?;

            let (
                svcs,
                dbs,
                nh_srv,
                nh_root,
                logs,
                metrics,
                engine_metrics,
                cache_hit_pct,
                sys_snap,
            ) = worker.join().expect("overview worker thread panicked")?;
            Ok((
                hb,
                hr,
                svcs,
                dbs,
                nh_srv,
                nh_root,
                logs,
                metrics,
                engine_metrics,
                cache_hit_pct,
                sys_snap,
            ))
        })?;

        let mut services = BTreeSet::new();
        let mut total_spans = 0u64;
        for row in svc_rows.iter() {
            let svc = row.get_str("service")?.unwrap_or("unknown");
            services.insert(svc.to_owned());
            total_spans += u64::try_from(row.get_i64("spans")?.unwrap_or(0)).unwrap_or(0);
        }

        let mut root_hist = LatHist::default();
        let mut total_requests = 0u64;
        let mut error_requests = 0u64;
        let mut total_dur_us = 0i128;
        let mut bucket_hists: Vec<LatHist> = vec![LatHist::default(); bucket_count];
        let mut bucket_errors: Vec<u64> = vec![0; bucket_count];
        let mut per_route: BTreeMap<String, (LatHist, u64)> = BTreeMap::new();
        let max_b = (bucket_count - 1) as i64;

        for row in http_bucket_rows.iter() {
            let b_raw = row.get_i64("b")?.unwrap_or(0).clamp(0, max_b);
            let b_idx = usize::try_from(b_raw).unwrap_or(0);
            let lb = usize::try_from(row.get_i64("lb")?.unwrap_or(0).max(0)).unwrap_or(0);
            let reqs = u64::try_from(row.get_i64("reqs")?.unwrap_or(0)).unwrap_or(0);
            let errs = u64::try_from(row.get_i64("errs")?.unwrap_or(0)).unwrap_or(0);
            let dur_sum = row.get_i64("dur_sum")?.unwrap_or(0);
            let dur_min = row.get_i64("dur_min")?.unwrap_or(0);
            let dur_max = row.get_i64("dur_max")?.unwrap_or(0);

            total_requests += reqs;
            error_requests += errs;
            total_dur_us += i128::from(dur_sum);
            root_hist.add_bin(lb, reqs, dur_min, dur_max);
            bucket_hists[b_idx].add_bin(lb, reqs, dur_min, dur_max);
            bucket_errors[b_idx] += errs;
        }

        for row in http_route_rows.iter() {
            let http_route = row.get_str("http_route")?.unwrap_or("");
            let ml = row.get_i64("ml")?.unwrap_or(0).max(0);
            let lb = usize::try_from(ml % 24).unwrap_or(0);
            let http_method = row.get_str("m")?.unwrap_or("");
            let route_key = if http_method.is_empty() {
                http_route.to_owned()
            } else {
                format!("{http_method} {http_route}")
            };
            let reqs = u64::try_from(row.get_i64("reqs")?.unwrap_or(0)).unwrap_or(0);
            let errs = u64::try_from(row.get_i64("errs")?.unwrap_or(0)).unwrap_or(0);
            let dur_min = row.get_i64("dur_min")?.unwrap_or(0);
            let dur_max = row.get_i64("dur_max")?.unwrap_or(0);
            let entry = per_route.entry(route_key).or_default();
            entry.0.add_bin(lb, reqs, dur_min, dur_max);
            entry.1 += errs;
        }

        for rows in nh_srv_rows.iter().chain(std::iter::once(&nh_root_rows)) {
            for row in rows.iter() {
                let name = row.get_str("name")?.unwrap_or("");
                let k = row.get_i64("k")?.unwrap_or(0).max(0);
                let lb = usize::try_from(k % 24).unwrap_or(0);
                let b_raw = (k / 24).clamp(0, max_b);
                let b_idx = usize::try_from(b_raw).unwrap_or(0);
                let reqs = u64::try_from(row.get_i64("reqs")?.unwrap_or(0)).unwrap_or(0);
                let errs = u64::try_from(row.get_i64("errs")?.unwrap_or(0)).unwrap_or(0);
                let dur_sum = row.get_i64("dur_sum")?.unwrap_or(0);
                let dur_min = row.get_i64("dur_min")?.unwrap_or(0);
                let dur_max = row.get_i64("dur_max")?.unwrap_or(0);

                total_requests += reqs;
                error_requests += errs;
                total_dur_us += i128::from(dur_sum);
                root_hist.add_bin(lb, reqs, dur_min, dur_max);
                bucket_hists[b_idx].add_bin(lb, reqs, dur_min, dur_max);
                bucket_errors[b_idx] += errs;
                let entry = per_route.entry(name.to_owned()).or_default();
                entry.0.add_bin(lb, reqs, dur_min, dur_max);
                entry.1 += errs;
            }
        }

        let mut bucket_db_us: Vec<(i128, u64)> = vec![(0, 0); bucket_count];
        let mut db_spans_total = 0u64;
        let mut db_dur_us_total = 0i128;
        for row in db_rows.iter() {
            let b_raw = row.get_i64("b")?.unwrap_or(0).clamp(0, max_b);
            let b_idx = usize::try_from(b_raw).unwrap_or(0);
            let cnt = u64::try_from(row.get_i64("db_cnt")?.unwrap_or(0)).unwrap_or(0);
            let dur = i128::from(row.get_i64("db_dur_us")?.unwrap_or(0));
            bucket_db_us[b_idx].0 += dur;
            bucket_db_us[b_idx].1 += cnt;
            db_spans_total += cnt;
            db_dur_us_total += dur;
        }

        let (total_logs, error_logs) = if log_rows.is_empty() {
            (0u64, 0u64)
        } else {
            let row = log_rows.row(0);
            (
                u64::try_from(row.get_i64("total")?.unwrap_or(0)).unwrap_or(0),
                u64::try_from(row.get_i64("errs")?.unwrap_or(0)).unwrap_or(0),
            )
        };
        let total_metrics = if metric_rows.is_empty() {
            0u64
        } else {
            u64::try_from(metric_rows.row(0).get_i64("c")?.unwrap_or(0)).unwrap_or(0)
        };

        let error_rate_pct = if total_requests == 0 {
            0.0
        } else {
            (error_requests as f64 / total_requests as f64) * 100.0
        };
        let p50_ms = root_hist.percentile_ms(50.0);
        let p95_ms = root_hist.percentile_ms(95.0);
        let p99_ms = root_hist.percentile_ms(99.0);
        let avg_ms = if total_requests == 0 {
            0.0
        } else {
            (total_dur_us as f64 / 1_000.0) / total_requests as f64
        };
        let avg_db_ms = if db_spans_total == 0 {
            0.0
        } else {
            (db_dur_us_total as f64 / 1_000.0) / db_spans_total as f64
        };

        let mut buckets = Vec::with_capacity(bucket_count);
        for i in 0..bucket_count {
            let ts_ms = ((i128::from(since_ns) + i as i128 * bucket_span_ns) / 1_000_000) as i64;
            let hist = &bucket_hists[i];
            let db_avg = if bucket_db_us[i].1 == 0 {
                0.0
            } else {
                (bucket_db_us[i].0 as f64 / 1_000.0) / bucket_db_us[i].1 as f64
            };
            buckets.push(json!({
                "ts_ms": ts_ms,
                "requests": hist.total,
                "errors": bucket_errors[i],
                "p50_ms": round3(hist.percentile_ms(50.0)),
                "p95_ms": round3(hist.percentile_ms(95.0)),
                "p99_ms": round3(hist.percentile_ms(99.0)),
                "avg_db_ms": round3(db_avg),
            }));
        }

        let mut routes: Vec<serde_json::Value> = per_route
            .into_iter()
            .map(|(route, (hist, errs))| {
                let count = hist.total;
                let err_pct = if count == 0 {
                    0.0
                } else {
                    (errs as f64 / count as f64) * 100.0
                };
                json!({
                    "route": route,
                    "requests": count,
                    "errors": errs,
                    "error_rate_pct": round3(err_pct),
                    "p50_ms": round3(hist.percentile_ms(50.0)),
                    "p95_ms": round3(hist.percentile_ms(95.0)),
                    "p99_ms": round3(hist.percentile_ms(99.0)),
                })
            })
            .collect();
        routes.sort_by(|a, b| b["requests"].as_u64().cmp(&a["requests"].as_u64()));
        routes.truncate(20);

        let (health_status, status_reasons) =
            evaluate_health(&engine_metrics, cache_hit_pct, &sys_snap);
        let engine_json = build_engine_json(
            &engine_metrics,
            cache_hit_pct,
            health_status,
            status_reasons,
        );

        Ok(json!({
            "window_secs": effective_window,
            "services": services.into_iter().collect::<Vec<_>>(),
            "kpis": {
                "total_requests": total_requests,
                "error_requests": error_requests,
                "error_rate_pct": round3(error_rate_pct),
                "throughput_rps": round3(total_requests as f64 / effective_window as f64),
                "p50_ms": round3(p50_ms),
                "p95_ms": round3(p95_ms),
                "p99_ms": round3(p99_ms),
                "avg_ms": round3(avg_ms),
                "total_spans": total_spans,
                "db_spans": db_spans_total,
                "avg_db_ms": round3(avg_db_ms),
                "total_logs": total_logs,
                "error_logs": error_logs,
                "total_metrics": total_metrics,
            },
            "system": sys_snap.to_json(),
            "engine": engine_json,
            "buckets": buckets,
            "routes": routes,
        }))
    }

    /// Lists recent traces matching `filter`, aggregating child spans per `trace_id`.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB query error.
    #[allow(clippy::cast_precision_loss)]
    pub fn list_traces(&self, filter: &TraceFilter) -> Result<serde_json::Value> {
        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(500)
        };
        let since_ns = if filter.window_secs > 0 {
            now_unix_ns().saturating_sub(filter.window_secs.saturating_mul(1_000_000_000))
        } else {
            0
        };
        let has_filter = filter
            .query
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || filter
                .status
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || filter.min_ms.is_some();
        let cursor = parse_trace_cursor(filter.after.as_deref(), filter.before.as_deref());
        let scan_limit = if has_filter {
            self.config.max_scan_rows
        } else {
            ((limit + 1) * 20).clamp(500, self.config.max_scan_rows)
        };

        let mut conn = self.db.connect();
        let svc = filter.service.as_deref().filter(|s| !s.is_empty());
        let is_error_status = filter
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("error"));
        let has_other_filter = filter
            .query
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || filter.min_ms.is_some();

        let rows = if is_error_status {
            let trace_cap = if has_other_filter { 500 } else { limit + 2 };
            let tid_rows = match &cursor {
                OtelCursor::After((cur_ns, _)) => {
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MAX(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 AND start_ns <= $2 AND service = $3 \
                             GROUP BY trace_id ORDER BY ts DESC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(
                            &stmt,
                            &[
                                Value::Int64(since_ns),
                                Value::Int64(*cur_ns),
                                Value::text(svc),
                            ],
                        )?
                    } else {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MAX(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 AND start_ns <= $2 \
                             GROUP BY trace_id ORDER BY ts DESC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(
                            &stmt,
                            &[Value::Int64(since_ns), Value::Int64(*cur_ns)],
                        )?
                    }
                }
                OtelCursor::Before((cur_ns, _)) => {
                    let lower_ns = since_ns.max(*cur_ns);
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MIN(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 AND service = $2 \
                             GROUP BY trace_id ORDER BY ts ASC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(lower_ns), Value::text(svc)])?
                    } else {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MIN(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 \
                             GROUP BY trace_id ORDER BY ts ASC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(lower_ns)])?
                    }
                }
                OtelCursor::First => {
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MAX(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 AND service = $2 \
                             GROUP BY trace_id ORDER BY ts DESC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(since_ns), Value::text(svc)])?
                    } else {
                        let stmt = self.db.prepare(&format!(
                            "SELECT trace_id, MAX(start_ns) AS ts FROM otel_spans \
                             WHERE status_code = 2 AND start_ns >= $1 \
                             GROUP BY trace_id ORDER BY ts DESC LIMIT {trace_cap}"
                        ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(since_ns)])?
                    }
                }
            };
            let mut tids: Vec<Value> = Vec::with_capacity(tid_rows.len());
            for row in tid_rows.iter() {
                if let Some(tid) = row.get_str("trace_id")?
                    && !tid.is_empty()
                {
                    tids.push(Value::text(tid));
                }
            }
            if tids.is_empty() {
                return Ok(json!({
                    "traces": [],
                    "total_scanned_spans": 0,
                    "has_more": false,
                    "has_prev": matches!(cursor, OtelCursor::After(_)),
                    "next_cursor": serde_json::Value::Null,
                    "prev_cursor": serde_json::Value::Null,
                }));
            }
            let placeholders: Vec<String> = (1..=tids.len()).map(|i| format!("${i}")).collect();
            let stmt = self.db.prepare(&format!(
                "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                        duration_us, status_code, http_method, http_route, http_status, db_statement \
                 FROM otel_spans \
                 WHERE trace_id IN ({})",
                placeholders.join(", ")
            ))?;
            conn.query_prepared(&stmt, &tids)?
        } else {
            match &cursor {
                OtelCursor::After((cur_ns, _)) => {
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 AND start_ns <= $2 AND service = $3 \
                         ORDER BY start_ns DESC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(
                            &stmt,
                            &[
                                Value::Int64(since_ns),
                                Value::Int64(*cur_ns),
                                Value::text(svc),
                            ],
                        )?
                    } else {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 AND start_ns <= $2 \
                         ORDER BY start_ns DESC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(
                            &stmt,
                            &[Value::Int64(since_ns), Value::Int64(*cur_ns)],
                        )?
                    }
                }
                OtelCursor::Before((cur_ns, _)) => {
                    let lower_ns = since_ns.max(*cur_ns);
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 AND service = $2 \
                         ORDER BY start_ns ASC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(lower_ns), Value::text(svc)])?
                    } else {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 \
                         ORDER BY start_ns ASC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(lower_ns)])?
                    }
                }
                OtelCursor::First => {
                    if let Some(svc) = svc {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 AND service = $2 \
                         ORDER BY start_ns DESC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(since_ns), Value::text(svc)])?
                    } else {
                        let stmt = self.db.prepare(&format!(
                        "SELECT trace_id, span_id, parent_span_id, kind, service, name, start_ns, \
                                duration_us, status_code, http_method, http_route, http_status, db_statement \
                         FROM otel_spans \
                         WHERE start_ns >= $1 \
                         ORDER BY start_ns DESC LIMIT {scan_limit}"
                    ))?;
                        conn.query_prepared(&stmt, &[Value::Int64(since_ns)])?
                    }
                }
            }
        };

        struct TraceSpanRow {
            trace_id: String,
            parent_span_id: String,
            kind: i64,
            service: String,
            name: String,
            start_ns: i64,
            dur_us: i64,
            status_code: i64,
            http_method: String,
            http_route: String,
            http_status: i64,
            db_stmt: String,
        }

        let mut known_spans: BTreeSet<(String, String)> = BTreeSet::new();
        let mut parsed: Vec<TraceSpanRow> = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            let trace_id = row.get_str("trace_id")?.unwrap_or("").to_owned();
            if trace_id.is_empty() {
                continue;
            }
            let span_id = row.get_str("span_id")?.unwrap_or("").to_owned();
            if !span_id.is_empty() {
                known_spans.insert((trace_id.clone(), span_id));
            }
            parsed.push(TraceSpanRow {
                trace_id,
                parent_span_id: row.get_str("parent_span_id")?.unwrap_or("").to_owned(),
                kind: row.get_i64("kind")?.unwrap_or(0),
                service: row.get_str("service")?.unwrap_or("unknown").to_owned(),
                name: row.get_str("name")?.unwrap_or("").to_owned(),
                start_ns: row.get_i64("start_ns")?.unwrap_or(0),
                dur_us: row.get_i64("duration_us")?.unwrap_or(0),
                status_code: row.get_i64("status_code")?.unwrap_or(0),
                http_method: row.get_str("http_method")?.unwrap_or("").to_owned(),
                http_route: row.get_str("http_route")?.unwrap_or("").to_owned(),
                http_status: row.get_i64("http_status")?.unwrap_or(0),
                db_stmt: row.get_str("db_statement")?.unwrap_or("").to_owned(),
            });
        }

        struct TraceAgg {
            trace_id: String,
            service: String,
            root_name: String,
            route: String,
            root_rank: u8,
            http_status: i64,
            status_code: i64,
            start_ns: i64,
            duration_us: i64,
            span_count: usize,
            db_span_count: usize,
            matched_query: bool,
        }

        let needle = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let format_route = |name: &str, method: &str, route: &str| -> String {
            if route.is_empty() {
                name.to_owned()
            } else if method.is_empty() {
                route.to_owned()
            } else {
                format!("{method} {route}")
            }
        };

        let mut map: BTreeMap<String, TraceAgg> = BTreeMap::new();
        for sp in parsed {
            let route_str = format_route(&sp.name, &sp.http_method, &sp.http_route);
            let matches_text = needle.as_ref().is_none_or(|q| {
                sp.trace_id.to_ascii_lowercase().contains(q)
                    || sp.name.to_ascii_lowercase().contains(q)
                    || sp.http_route.to_ascii_lowercase().contains(q)
                    || route_str.to_ascii_lowercase().contains(q)
                    || sp.db_stmt.to_ascii_lowercase().contains(q)
                    || sp.service.to_ascii_lowercase().contains(q)
            });

            let has_local_parent = !sp.parent_span_id.is_empty()
                && known_spans.contains(&(sp.trace_id.clone(), sp.parent_span_id.clone()));
            let rank: u8 = if sp.parent_span_id.is_empty() {
                4
            } else if !has_local_parent && (sp.kind == 2 || !sp.http_route.is_empty()) {
                3
            } else if !has_local_parent && !sp.name.starts_with("rizzdb.") {
                2
            } else if !sp.name.starts_with("rizzdb.") {
                1
            } else {
                0
            };

            let entry = map.entry(sp.trace_id.clone()).or_insert_with(|| TraceAgg {
                trace_id: sp.trace_id.clone(),
                service: sp.service.clone(),
                root_name: sp.name.clone(),
                route: route_str.clone(),
                root_rank: rank,
                http_status: sp.http_status,
                status_code: sp.status_code,
                start_ns: sp.start_ns,
                duration_us: sp.dur_us,
                span_count: 0,
                db_span_count: 0,
                matched_query: false,
            });
            entry.span_count += 1;
            if sp.name.starts_with("rizzdb.") {
                entry.db_span_count += 1;
            }
            if matches_text {
                entry.matched_query = true;
            }
            if sp.status_code == 2 || sp.http_status >= 500 {
                entry.status_code = 2;
            }
            let better_root =
                rank > entry.root_rank || (rank == entry.root_rank && sp.start_ns < entry.start_ns);
            if better_root {
                entry.service = sp.service;
                entry.root_name = sp.name;
                entry.route = route_str;
                entry.root_rank = rank;
                entry.http_status = sp.http_status;
                entry.start_ns = sp.start_ns;
                entry.duration_us = sp.dur_us;
            } else if sp.start_ns < entry.start_ns {
                entry.start_ns = sp.start_ns;
            }
        }

        let mut traces: Vec<TraceAgg> = map
            .into_values()
            .filter(|t| t.matched_query)
            .filter(|t| match filter.status.as_deref() {
                Some("error") => t.status_code == 2 || t.http_status >= 500,
                Some("ok") => t.status_code != 2 && t.http_status < 500,
                _ => true,
            })
            .filter(|t| {
                filter
                    .min_ms
                    .is_none_or(|min_ms| (t.duration_us as f64 / 1_000.0) >= min_ms)
            })
            .filter(|t| match &cursor {
                OtelCursor::First => true,
                OtelCursor::After((cur_ns, cur_tid)) => {
                    t.start_ns < *cur_ns
                        || (t.start_ns == *cur_ns && t.trace_id.as_str() < cur_tid.as_str())
                }
                OtelCursor::Before((cur_ns, cur_tid)) => {
                    t.start_ns > *cur_ns
                        || (t.start_ns == *cur_ns && t.trace_id.as_str() > cur_tid.as_str())
                }
            })
            .collect();

        let is_before = matches!(cursor, OtelCursor::Before(_));
        let is_after = matches!(cursor, OtelCursor::After(_));
        if is_before {
            traces.sort_by(|a, b| {
                a.start_ns
                    .cmp(&b.start_ns)
                    .then(a.trace_id.cmp(&b.trace_id))
            });
        } else {
            traces.sort_by(|a, b| {
                b.start_ns
                    .cmp(&a.start_ns)
                    .then(b.trace_id.cmp(&a.trace_id))
            });
        }
        let had_extra = traces.len() > limit;
        traces.truncate(limit);
        if is_before {
            traces.reverse();
        }
        let has_more = if is_before {
            !traces.is_empty()
        } else {
            had_extra
        };
        let has_prev = if is_before {
            had_extra
        } else if is_after {
            !traces.is_empty()
        } else {
            false
        };
        let next_cursor = if has_more {
            traces
                .last()
                .map(|t| format!("{}_{}", t.start_ns, t.trace_id))
        } else {
            None
        };
        let prev_cursor = if has_prev {
            traces
                .first()
                .map(|t| format!("{}_{}", t.start_ns, t.trace_id))
        } else {
            None
        };

        let out: Vec<serde_json::Value> = traces
            .into_iter()
            .map(|t| {
                json!({
                    "trace_id": t.trace_id,
                    "service": t.service,
                    "name": t.root_name,
                    "route": t.route,
                    "http_status": t.http_status,
                    "status": if t.status_code == 2 || t.http_status >= 500 { "error" } else { "ok" },
                    "start_ms": t.start_ns / 1_000_000,
                    "duration_ms": round3(t.duration_us as f64 / 1_000.0),
                    "span_count": t.span_count,
                    "db_span_count": t.db_span_count,
                })
            })
            .collect();

        Ok(json!({
            "traces": out,
            "limit": limit,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
        }))
    }

    /// Returns all spans (sorted for waterfall rendering) and correlated logs for `trace_id`.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB query error.
    #[allow(clippy::cast_precision_loss)]
    pub fn get_trace(&self, trace_id: &str) -> Result<serde_json::Value> {
        let mut conn = self.db.connect();
        let span_stmt = self.db.prepare(
            "SELECT id, span_id, parent_span_id, service, name, kind, start_ns, end_ns, \
                    duration_us, status_code, http_method, http_route, http_status, \
                    db_statement, db_plan, attributes_json \
             FROM otel_spans \
             WHERE trace_id = $1 \
             ORDER BY start_ns ASC, id ASC",
        )?;
        let span_rows = conn.query_prepared(&span_stmt, &[Value::text(trace_id)])?;

        let mut trace_start_ns = i64::MAX;
        let mut trace_end_ns = i64::MIN;
        let mut spans = Vec::with_capacity(span_rows.len());
        for row in span_rows.iter() {
            let start_ns = row.get_i64("start_ns")?.unwrap_or(0);
            let end_ns = row.get_i64("end_ns")?.unwrap_or(start_ns);
            trace_start_ns = trace_start_ns.min(start_ns);
            trace_end_ns = trace_end_ns.max(end_ns);
            let dur_us = row.get_i64("duration_us")?.unwrap_or(0);
            let attrs_raw = row.get_str("attributes_json")?.unwrap_or("{}");
            let attrs: serde_json::Value =
                serde_json::from_str(attrs_raw).unwrap_or_else(|_| json!({}));
            spans.push(json!({
                "span_id": row.get_str("span_id")?.unwrap_or(""),
                "parent_span_id": row.get_str("parent_span_id")?.unwrap_or(""),
                "service": row.get_str("service")?.unwrap_or(""),
                "name": row.get_str("name")?.unwrap_or(""),
                "kind": row.get_i64("kind")?.unwrap_or(0),
                "start_ns": start_ns,
                "end_ns": end_ns,
                "duration_ms": round3(dur_us as f64 / 1_000.0),
                "status_code": row.get_i64("status_code")?.unwrap_or(0),
                "http_method": row.get_str("http_method")?.unwrap_or(""),
                "http_route": row.get_str("http_route")?.unwrap_or(""),
                "http_status": row.get_i64("http_status")?.unwrap_or(0),
                "db_statement": row.get_str("db_statement")?.unwrap_or(""),
                "db_plan": row.get_str("db_plan")?.unwrap_or(""),
                "attributes": attrs,
            }));
        }
        if trace_start_ns == i64::MAX {
            trace_start_ns = 0;
            trace_end_ns = 0;
        }
        let total_ms = (trace_end_ns.saturating_sub(trace_start_ns) as f64) / 1_000_000.0;
        for sp in &mut spans {
            let s = sp["start_ns"].as_i64().unwrap_or(trace_start_ns);
            let offset_ms = (s.saturating_sub(trace_start_ns) as f64) / 1_000_000.0;
            if let Some(obj) = sp.as_object_mut() {
                obj.insert("offset_ms".to_owned(), json!(round3(offset_ms)));
            }
        }

        let log_stmt = self.db.prepare(
            "SELECT id, timestamp_ns, service, severity_text, span_id, body, attributes_json \
             FROM otel_logs \
             WHERE trace_id = $1 \
             ORDER BY timestamp_ns ASC, id ASC",
        )?;
        let log_rows = conn.query_prepared(&log_stmt, &[Value::text(trace_id)])?;
        let mut logs = Vec::with_capacity(log_rows.len());
        for row in log_rows.iter() {
            let ts_ns = row.get_i64("timestamp_ns")?.unwrap_or(0);
            let attrs_raw = row.get_str("attributes_json")?.unwrap_or("{}");
            let attrs: serde_json::Value =
                serde_json::from_str(attrs_raw).unwrap_or_else(|_| json!({}));
            logs.push(json!({
                "id": row.get_i64("id")?.unwrap_or(0),
                "timestamp_ms": ts_ns / 1_000_000,
                "service": row.get_str("service")?.unwrap_or(""),
                "severity": row.get_str("severity_text")?.unwrap_or("INFO"),
                "trace_id": trace_id,
                "span_id": row.get_str("span_id")?.unwrap_or(""),
                "body": row.get_str("body")?.unwrap_or(""),
                "attributes": attrs,
            }));
        }

        Ok(json!({
            "trace_id": trace_id,
            "start_ms": trace_start_ns / 1_000_000,
            "total_ms": round3(total_ms),
            "spans": spans,
            "logs": logs,
        }))
    }

    /// Queries structured logs with service, severity, `trace_id`, and keyword filters.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB query error.
    pub fn query_logs(&self, filter: &LogFilter) -> Result<serde_json::Value> {
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let since_ns = if filter.window_secs > 0 {
            now_unix_ns().saturating_sub(filter.window_secs.saturating_mul(1_000_000_000))
        } else {
            0
        };
        let cursor = parse_log_cursor(filter.after.as_deref(), filter.before.as_deref());
        let has_post_filter = filter.service.as_deref().is_some_and(|s| !s.is_empty())
            || filter.severity.as_deref().is_some_and(|s| !s.is_empty())
            || filter
                .query
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let scan_limit = if has_post_filter {
            ((limit + 1) * 10).clamp(500, self.config.max_scan_rows)
        } else {
            limit + 1
        };

        let mut conn = self.db.connect();
        let rows = if let Some(tid) = filter.trace_id.as_deref().filter(|s| !s.is_empty()) {
            match cursor {
                OtelCursor::First => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE trace_id = $1 \
                         ORDER BY timestamp_ns DESC, id DESC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(&stmt, &[Value::text(tid)])?
                }
                OtelCursor::After((ts, id)) => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE trace_id = $1 AND (timestamp_ns < $2 OR (timestamp_ns = $2 AND id < $3)) \
                         ORDER BY timestamp_ns DESC, id DESC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(
                        &stmt,
                        &[Value::text(tid), Value::Int64(ts), Value::Int64(id)],
                    )?
                }
                OtelCursor::Before((ts, id)) => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE trace_id = $1 AND (timestamp_ns > $2 OR (timestamp_ns = $2 AND id > $3)) \
                         ORDER BY timestamp_ns ASC, id ASC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(
                        &stmt,
                        &[Value::text(tid), Value::Int64(ts), Value::Int64(id)],
                    )?
                }
            }
        } else {
            match cursor {
                OtelCursor::First => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE timestamp_ns >= $1 \
                         ORDER BY timestamp_ns DESC, id DESC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(&stmt, &[Value::Int64(since_ns)])?
                }
                OtelCursor::After((ts, id)) => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE timestamp_ns >= $1 AND (timestamp_ns < $2 OR (timestamp_ns = $2 AND id < $3)) \
                         ORDER BY timestamp_ns DESC, id DESC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(
                        &stmt,
                        &[Value::Int64(since_ns), Value::Int64(ts), Value::Int64(id)],
                    )?
                }
                OtelCursor::Before((ts, id)) => {
                    let stmt = self.db.prepare(&format!(
                        "SELECT id, timestamp_ns, service, severity_num, severity_text, trace_id, \
                                span_id, body, attributes_json \
                         FROM otel_logs \
                         WHERE timestamp_ns >= $1 AND (timestamp_ns > $2 OR (timestamp_ns = $2 AND id > $3)) \
                         ORDER BY timestamp_ns ASC, id ASC LIMIT {scan_limit}"
                    ))?;
                    conn.query_prepared(
                        &stmt,
                        &[Value::Int64(since_ns), Value::Int64(ts), Value::Int64(id)],
                    )?
                }
            }
        };

        let svc_filter = filter.service.as_deref().filter(|s| !s.is_empty());
        let sev_filter = filter
            .severity
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let needle = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut collected: Vec<(i64, i64, serde_json::Value)> = Vec::new();
        for row in rows.iter() {
            let service = row.get_str("service")?.unwrap_or("");
            let severity = row.get_str("severity_text")?.unwrap_or("INFO");
            let body = row.get_str("body")?.unwrap_or("");
            let attrs_raw = row.get_str("attributes_json")?.unwrap_or("{}");
            if let Some(s) = svc_filter
                && service != s
            {
                continue;
            }
            if let Some(sev) = &sev_filter {
                let norm = if sev == "WARNING" {
                    "WARN"
                } else {
                    sev.as_str()
                };
                if severity != norm {
                    continue;
                }
            }
            if let Some(q) = &needle
                && !body.to_ascii_lowercase().contains(q)
                && !attrs_raw.to_ascii_lowercase().contains(q)
                && !service.to_ascii_lowercase().contains(q)
            {
                continue;
            }
            let id = row.get_i64("id")?.unwrap_or(0);
            let ts_ns = row.get_i64("timestamp_ns")?.unwrap_or(0);
            let attrs: serde_json::Value =
                serde_json::from_str(attrs_raw).unwrap_or_else(|_| json!({}));
            collected.push((
                ts_ns,
                id,
                json!({
                    "id": id,
                    "timestamp_ms": ts_ns / 1_000_000,
                    "service": service,
                    "severity": severity,
                    "severity_num": row.get_i64("severity_num")?.unwrap_or(9),
                    "trace_id": row.get_str("trace_id")?.unwrap_or(""),
                    "span_id": row.get_str("span_id")?.unwrap_or(""),
                    "body": body,
                    "attributes": attrs,
                }),
            ));
            if collected.len() > limit {
                break;
            }
        }

        let is_before = matches!(cursor, OtelCursor::Before(_));
        let is_after = matches!(cursor, OtelCursor::After(_));
        let had_extra = collected.len() > limit;
        collected.truncate(limit);
        if is_before {
            collected.reverse();
        }
        let has_more = if is_before {
            !collected.is_empty()
        } else {
            had_extra
        };
        let has_prev = if is_before {
            had_extra
        } else if is_after {
            !collected.is_empty()
        } else {
            false
        };
        let next_cursor = if has_more {
            collected.last().map(|(ts, id, _)| format!("{ts}_{id}"))
        } else {
            None
        };
        let prev_cursor = if has_prev {
            collected.first().map(|(ts, id, _)| format!("{ts}_{id}"))
        } else {
            None
        };
        let out: Vec<serde_json::Value> = collected.into_iter().map(|(_, _, v)| v).collect();

        Ok(json!({
            "logs": out,
            "limit": limit,
            "has_more": has_more,
            "has_prev": has_prev,
            "next_cursor": next_cursor,
            "prev_cursor": prev_cursor,
        }))
    }

    /// Lists available metric descriptors and returns time-bucketed series (`min`, `avg`, `max`,
    /// `sum`, `count`) for the selected metric name.
    ///
    /// # Errors
    ///
    /// Returns any RizzDB query error.
    #[allow(clippy::cast_precision_loss)]
    pub fn query_metrics(
        &self,
        name: Option<&str>,
        service: Option<&str>,
        window_secs: i64,
    ) -> Result<serde_json::Value> {
        let now_ns = now_unix_ns();
        let effective_window = window_secs.clamp(60, 7 * 86_400);
        let since_ns = now_ns.saturating_sub(effective_window.saturating_mul(1_000_000_000));

        let mut conn = self.db.connect();
        let cat_rows =
            conn.query_prepared(&self.rollups.metrics_catalog, &[Value::Int64(since_ns)])?;

        let mut catalog: BTreeMap<String, (String, String, BTreeSet<String>, u64)> =
            BTreeMap::new();
        for row in cat_rows.iter() {
            let mname = row.get_str("name")?.unwrap_or("").to_owned();
            if mname.is_empty() {
                continue;
            }
            let mtype = row.get_str("metric_type")?.unwrap_or("gauge");
            let unit = row.get_str("unit")?.unwrap_or("");
            let svc = row.get_str("service")?.unwrap_or("unknown");
            let pts = u64::try_from(row.get_i64("pts")?.unwrap_or(0)).unwrap_or(0);
            let entry = catalog
                .entry(mname)
                .or_insert_with(|| (mtype.to_owned(), unit.to_owned(), BTreeSet::new(), 0));
            entry.2.insert(svc.to_owned());
            entry.3 += pts;
        }

        let selected_name = name
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| catalog.keys().next().cloned());

        let metrics_list: Vec<serde_json::Value> = catalog
            .iter()
            .map(|(mname, (mtype, unit, svcs, pts))| {
                json!({
                    "name": mname,
                    "type": mtype,
                    "unit": unit,
                    "services": svcs.iter().cloned().collect::<Vec<_>>(),
                    "points": pts,
                })
            })
            .collect();

        let mut series = Vec::new();
        let mut latest_value: Option<f64> = None;
        let mut selected_unit = String::new();
        let mut selected_type = String::new();

        if let Some(target) = &selected_name {
            if let Some((t, u, _, _)) = catalog.get(target) {
                selected_type.clone_from(t);
                selected_unit.clone_from(u);
            }
            let bucket_count = 30usize;
            let bucket_span_ns =
                ((effective_window as i128 * 1_000_000_000) / bucket_count as i128).max(1);
            let bucket_span_ns_i64 = i64::try_from(bucket_span_ns).unwrap_or(i64::MAX);
            let svc_filter = service.filter(|s| !s.is_empty());

            let agg_rows = if let Some(svc) = svc_filter {
                conn.query_prepared(
                    &self.rollups.metrics_series_svc,
                    &[
                        Value::Int64(since_ns),
                        Value::Int64(bucket_span_ns_i64),
                        Value::text(target),
                        Value::text(svc),
                    ],
                )?
            } else {
                conn.query_prepared(
                    &self.rollups.metrics_series_all,
                    &[
                        Value::Int64(since_ns),
                        Value::Int64(bucket_span_ns_i64),
                        Value::text(target),
                    ],
                )?
            };

            let latest_rows = if let Some(svc) = svc_filter {
                conn.query_prepared(
                    &self.rollups.metrics_latest_svc,
                    &[
                        Value::text(target),
                        Value::Int64(since_ns),
                        Value::text(svc),
                    ],
                )?
            } else {
                conn.query_prepared(
                    &self.rollups.metrics_latest_all,
                    &[Value::text(target), Value::Int64(since_ns)],
                )?
            };
            if !latest_rows.is_empty() {
                latest_value = latest_rows.row(0).get_f64("value_f64")?;
            }

            let mut buckets: Vec<(u64, f64, f64, f64)> =
                vec![(0, f64::INFINITY, f64::NEG_INFINITY, 0.0); bucket_count];
            let max_b = (bucket_count - 1) as i64;
            for row in agg_rows.iter() {
                let b_raw = row.get_i64("b")?.unwrap_or(0).clamp(0, max_b);
                let idx = usize::try_from(b_raw).unwrap_or(0);
                let cnt = u64::try_from(row.get_i64("cnt")?.unwrap_or(0)).unwrap_or(0);
                if cnt == 0 {
                    continue;
                }
                let mn = row.get_f64("mn")?.unwrap_or(0.0);
                let mx = row.get_f64("mx")?.unwrap_or(0.0);
                let sm = row.get_f64("sm")?.unwrap_or(0.0);
                let b = &mut buckets[idx];
                b.0 += cnt;
                b.1 = b.1.min(mn);
                b.2 = b.2.max(mx);
                b.3 += sm;
            }

            for (i, (cnt, mn, mx, sum)) in buckets.into_iter().enumerate() {
                let ts_ms =
                    ((i128::from(since_ns) + i as i128 * bucket_span_ns) / 1_000_000) as i64;
                if cnt == 0 {
                    series.push(json!({
                        "ts_ms": ts_ms,
                        "count": 0,
                        "min": serde_json::Value::Null,
                        "avg": serde_json::Value::Null,
                        "max": serde_json::Value::Null,
                        "sum": 0.0,
                    }));
                } else {
                    series.push(json!({
                        "ts_ms": ts_ms,
                        "count": cnt,
                        "min": round3(mn),
                        "avg": round3(sum / cnt as f64),
                        "max": round3(mx),
                        "sum": round3(sum),
                    }));
                }
            }
        }

        Ok(json!({
            "window_secs": effective_window,
            "selected": selected_name,
            "type": selected_type,
            "unit": selected_unit,
            "latest": latest_value.map(round3),
            "metrics": metrics_list,
            "series": series,
        }))
    }
}

fn max_table_id(db: &Database, table: &str) -> Result<i64> {
    let rows = db.query(&format!("SELECT MAX(id) AS m FROM {table}"))?;
    if rows.is_empty() {
        return Ok(0);
    }
    Ok(rows.row(0).get_i64("m")?.unwrap_or(0))
}

#[allow(clippy::too_many_arguments)]
fn collect_number_points(
    next_id: &AtomicI64,
    service: &Value,
    name: &Value,
    metric_type: &Value,
    unit: &Value,
    empty_json: &Value,
    dps: Option<&serde_json::Value>,
    out: &mut Vec<Vec<Value>>,
) {
    let Some(arr) = dps.and_then(serde_json::Value::as_array) else {
        return;
    };
    out.reserve(arr.len());
    let mut attrs_buf = String::new();
    for dp in arr {
        let ts_ns = json_i64(dp.get("timeUnixNano")).unwrap_or_else(now_unix_ns);
        #[allow(clippy::cast_precision_loss)]
        let val = json_f64(dp.get("asDouble"))
            .or_else(|| json_i64(dp.get("asInt")).map(|i| i as f64))
            .unwrap_or(0.0);
        let attrs_val = match dp
            .get("attributes")
            .and_then(serde_json::Value::as_array)
            .filter(|a| !a.is_empty())
        {
            None => empty_json.clone(),
            Some(attrs) => {
                format_otlp_attributes_into(attrs, &mut attrs_buf, |_, _| {});
                Value::text(&attrs_buf)
            }
        };
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        out.push(vec![
            Value::Int64(id),
            Value::Int64(ts_ns),
            service.clone(),
            name.clone(),
            metric_type.clone(),
            unit.clone(),
            Value::float(val),
            Value::Int64(1),
            attrs_val,
        ]);
    }
}

fn extract_service_name(resource: Option<&serde_json::Value>) -> String {
    if let Some(arr) = resource
        .and_then(|r| r.get("attributes"))
        .and_then(serde_json::Value::as_array)
    {
        for item in arr {
            if item.get("key").and_then(serde_json::Value::as_str) == Some("service.name")
                && let Some(v) = item.get("value")
            {
                if let Some(s) = otlp_str_ref(v)
                    && !s.is_empty()
                {
                    return s.to_owned();
                }
                let decoded = decode_otlp_any_value(v);
                if !decoded.is_null() {
                    let s = decoded.to_string();
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
    }
    "unknown".to_owned()
}

#[inline]
fn otlp_str_ref(v: &serde_json::Value) -> Option<&str> {
    v.get("stringValue")
        .and_then(serde_json::Value::as_str)
        .or_else(|| v.as_str())
}

#[inline]
fn otlp_i64(v: &serde_json::Value) -> Option<i64> {
    json_i64(v.get("intValue"))
        .or_else(|| json_i64(v.get("stringValue")))
        .or_else(|| json_i64(Some(v)))
}

fn write_json_quoted(buf: &mut String, s: &str) {
    use std::fmt::Write as _;
    buf.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if start < i {
            buf.push_str(&s[start..i]);
        }
        match esc {
            Some(e) => buf.push_str(e),
            None => {
                let _ = write!(buf, "\\u{b:04x}");
            }
        }
        start = i + 1;
    }
    if start < s.len() {
        buf.push_str(&s[start..]);
    }
    buf.push('"');
}

fn format_otlp_attributes_into<'a, F: FnMut(&'a str, &'a serde_json::Value)>(
    arr: &'a [serde_json::Value],
    buf: &mut String,
    mut on_attr: F,
) {
    use std::fmt::Write as _;
    buf.clear();
    buf.push('{');
    let mut first = true;
    for item in arr {
        let Some(key) = item.get("key").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(v) = item.get("value") else {
            continue;
        };
        on_attr(key, v);
        if !first {
            buf.push(',');
        }
        first = false;
        write_json_quoted(buf, key);
        buf.push(':');
        if let Some(s) = v.get("stringValue").and_then(serde_json::Value::as_str) {
            write_json_quoted(buf, s);
        } else if let Some(i) = json_i64(v.get("intValue")) {
            let _ = write!(buf, "{i}");
        } else if let Some(b) = v.get("boolValue").and_then(serde_json::Value::as_bool) {
            buf.push_str(if b { "true" } else { "false" });
        } else if let Some(f) = json_f64(v.get("doubleValue")) {
            if f.is_finite() {
                let _ = write!(buf, "{f}");
            } else {
                buf.push_str("null");
            }
        } else {
            let _ = write!(buf, "{}", decode_otlp_any_value(v));
        }
    }
    buf.push('}');
}

fn parse_otlp_attributes(val: Option<&serde_json::Value>) -> Map<String, serde_json::Value> {
    let mut out = Map::new();
    let Some(arr) = val.and_then(serde_json::Value::as_array) else {
        return out;
    };
    for item in arr {
        let Some(key) = item.get("key").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(v) = item.get("value") {
            out.insert(key.to_owned(), decode_otlp_any_value(v));
        }
    }
    out
}

fn decode_otlp_any_value(v: &serde_json::Value) -> serde_json::Value {
    if let Some(s) = v.get("stringValue").and_then(serde_json::Value::as_str) {
        return serde_json::Value::String(s.to_owned());
    }
    if let Some(i) = json_i64(v.get("intValue")) {
        return json!(i);
    }
    if let Some(f) = json_f64(v.get("doubleValue")) {
        return json!(f);
    }
    if let Some(b) = v.get("boolValue").and_then(serde_json::Value::as_bool) {
        return serde_json::Value::Bool(b);
    }
    if let Some(arr) = v
        .get("arrayValue")
        .and_then(|a| a.get("values"))
        .and_then(serde_json::Value::as_array)
    {
        return serde_json::Value::Array(arr.iter().map(decode_otlp_any_value).collect());
    }
    if let Some(kv) = v.get("kvlistValue").and_then(|k| k.get("values")) {
        return serde_json::Value::Object(parse_otlp_attributes(Some(kv)));
    }
    v.clone()
}

fn extract_any_value_text(v: Option<&serde_json::Value>) -> std::borrow::Cow<'_, str> {
    let Some(v) = v else {
        return std::borrow::Cow::Borrowed("");
    };
    if let Some(s) = v.get("stringValue").and_then(serde_json::Value::as_str) {
        return std::borrow::Cow::Borrowed(s);
    }
    if let Some(s) = v.as_str() {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(decode_otlp_any_value(v).to_string())
}

fn json_str_ref(v: Option<&serde_json::Value>) -> &str {
    v.and_then(serde_json::Value::as_str).unwrap_or("")
}

#[inline]
fn text_or_shared(s: &str, empty: &Value) -> Value {
    if s.is_empty() {
        empty.clone()
    } else {
        Value::text(s)
    }
}

fn json_i64(v: Option<&serde_json::Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    v.as_str().and_then(|s| s.parse::<i64>().ok())
}

fn json_f64(v: Option<&serde_json::Value>) -> Option<f64> {
    let v = v?;
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    v.as_str().and_then(|s| s.parse::<f64>().ok())
}

fn normalize_severity(raw: &str, sev_num: i64) -> &'static str {
    match raw.to_ascii_uppercase().as_str() {
        "TRACE" => "TRACE",
        "DEBUG" => "DEBUG",
        "INFO" => "INFO",
        "WARN" | "WARNING" => "WARN",
        "ERROR" => "ERROR",
        "FATAL" | "CRITICAL" => "FATAL",
        _ => match sev_num {
            1..=4 => "TRACE",
            5..=8 => "DEBUG",
            9..=12 => "INFO",
            13..=16 => "WARN",
            17..=20 => "ERROR",
            21.. => "FATAL",
            _ => "INFO",
        },
    }
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

fn evaluate_health(
    metrics: &rizzdb::DatabaseMetrics,
    cache_hit_pct: f64,
    sys: &SystemSnapshot,
) -> (&'static str, Vec<String>) {
    let e = &metrics.engine;
    let lsm = &e.lsm;
    let ret = &e.retention;
    let bc = &e.block_cache;

    let mut degraded: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if lsm.corrupt_trees > 0 {
        degraded.push(format!("Corrupt LSM trees: {}", lsm.corrupt_trees));
    }
    if lsm.checkpoint_task_dead {
        degraded.push("Background checkpoint task stopped".to_owned());
    }
    if lsm.flush_failures > 0 {
        degraded.push(format!("LSM flush failures: {}", lsm.flush_failures));
    }
    if lsm.stall_timeouts > 0 {
        degraded.push(format!("LSM write stall timeouts: {}", lsm.stall_timeouts));
    }
    if let Some(mem_pct) = sys.memory_utilization_pct {
        if mem_pct >= 90.0 {
            degraded.push(format!("Memory usage critical ({mem_pct:.1}%)"));
        } else if mem_pct >= 80.0 {
            warnings.push(format!("Memory usage elevated ({mem_pct:.1}%)"));
        }
    }
    if let Some(disk_pct) = sys.disk_utilization_pct {
        if disk_pct >= 90.0 {
            degraded.push(format!("Disk usage critical ({disk_pct:.1}%)"));
        } else if disk_pct >= 80.0 {
            warnings.push(format!("Disk usage elevated ({disk_pct:.1}%)"));
        }
    }
    if lsm.stalls > 0 {
        warnings.push(format!("LSM write stalls observed: {}", lsm.stalls));
    }
    if ret.over_budget {
        warnings.push("MVCC version retention over budget".to_owned());
    }
    if ret.revocations > 0 || ret.expirations > 0 {
        warnings.push(format!(
            "MVCC snapshot revocations/expirations: {}/{}",
            ret.revocations, ret.expirations
        ));
    }
    if bc.evictions > 0 && bc.hits + bc.misses >= 200 && cache_hit_pct < 80.0 {
        warnings.push(format!("Low block cache hit ratio ({cache_hit_pct:.1}%)"));
    }
    if let Some(limit) = metrics.query_memory_limit_bytes
        && limit > 0
    {
        #[allow(clippy::cast_precision_loss)]
        let q_pct = (metrics.query_memory_used_bytes as f64 / limit as f64) * 100.0;
        if q_pct >= 85.0 {
            warnings.push(format!("Query memory pool high ({q_pct:.1}%)"));
        }
    }

    if !degraded.is_empty() {
        degraded.extend(warnings);
        ("degraded", degraded)
    } else if !warnings.is_empty() {
        ("warning", warnings)
    } else {
        ("healthy", Vec::new())
    }
}

#[allow(clippy::cast_precision_loss)]
fn build_engine_json(
    metrics: &rizzdb::DatabaseMetrics,
    cache_hit_pct: f64,
    health_status: &str,
    status_reasons: Vec<String>,
) -> serde_json::Value {
    let e = &metrics.engine;
    let bc = &e.block_cache;
    let ret = &e.retention;
    let lsm = &e.lsm;
    let idx = &e.indexes;

    let bloom_skip_pct = (bc.filter_probes > 0)
        .then(|| round3((bc.filter_negatives as f64 / bc.filter_probes as f64) * 100.0));
    let scan_total = lsm.scan.rows_examined + lsm.scan.rows_skipped;
    let zone_map_skip_pct = (scan_total > 0)
        .then(|| round3((lsm.scan.rows_skipped as f64 / scan_total as f64) * 100.0));
    let write_amp = (e.wal_appended_bytes > 0).then(|| {
        let written = lsm.flush_bytes.saturating_add(lsm.compaction_bytes);
        round3(written as f64 / e.wal_appended_bytes as f64)
    });
    let durability_lag = e.assigned_ts.get().saturating_sub(e.durable_ts.get());
    let horizon_lag = e
        .visible_ts
        .get()
        .saturating_sub(ret.horizons.version.get());
    let active_pins = ret.ages.read_write.count + ret.ages.read_only.count;

    let mut m = Map::with_capacity(64);
    m.insert("status".to_owned(), json!(health_status));
    m.insert("status_reasons".to_owned(), json!(status_reasons));
    m.insert("wal_appended_bytes".to_owned(), json!(e.wal_appended_bytes));
    m.insert("wal_retained_bytes".to_owned(), json!(e.wal_retained_bytes));
    m.insert(
        "wal_segment_size_bytes".to_owned(),
        json!(e.wal_segment_size),
    );
    m.insert("assigned_ts".to_owned(), json!(e.assigned_ts.get()));
    m.insert("durable_ts".to_owned(), json!(e.durable_ts.get()));
    m.insert("visible_ts".to_owned(), json!(e.visible_ts.get()));
    m.insert("durability_lag".to_owned(), json!(durability_lag));
    m.insert("gc_passes".to_owned(), json!(ret.gc_passes));
    m.insert(
        "gc_versions_removed".to_owned(),
        json!(ret.gc_versions_removed),
    );
    m.insert("active_pins".to_owned(), json!(active_pins));
    m.insert(
        "pins_read_write".to_owned(),
        json!(ret.ages.read_write.count),
    );
    m.insert("pins_read_only".to_owned(), json!(ret.ages.read_only.count));
    m.insert(
        "oldest_rw_pin_ms".to_owned(),
        json!(round3(ret.ages.read_write.oldest.as_secs_f64() * 1000.0)),
    );
    m.insert(
        "oldest_ro_pin_ms".to_owned(),
        json!(round3(ret.ages.read_only.oldest.as_secs_f64() * 1000.0)),
    );
    m.insert("horizon_lag".to_owned(), json!(horizon_lag));
    m.insert(
        "retention_retained_bytes".to_owned(),
        json!(ret.retained_bytes),
    );
    m.insert("retention_live_bytes".to_owned(), json!(ret.live_bytes));
    m.insert("retention_budget_bytes".to_owned(), json!(ret.budget));
    m.insert("retention_over_budget".to_owned(), json!(ret.over_budget));
    m.insert("snapshot_revocations".to_owned(), json!(ret.revocations));
    m.insert("txn_expirations".to_owned(), json!(ret.expirations));
    m.insert("cache_hit_pct".to_owned(), json!(round3(cache_hit_pct)));
    m.insert("cache_bytes".to_owned(), json!(bc.bytes));
    m.insert("cache_capacity_bytes".to_owned(), json!(bc.capacity_bytes));
    m.insert("cache_blocks".to_owned(), json!(bc.blocks));
    m.insert("cache_hits".to_owned(), json!(bc.hits));
    m.insert("cache_misses".to_owned(), json!(bc.misses));
    m.insert("cache_evictions".to_owned(), json!(bc.evictions));
    m.insert("bloom_probes".to_owned(), json!(bc.filter_probes));
    m.insert("bloom_negatives".to_owned(), json!(bc.filter_negatives));
    m.insert("bloom_skip_pct".to_owned(), json!(bloom_skip_pct));
    m.insert(
        "query_memory_used_bytes".to_owned(),
        json!(metrics.query_memory_used_bytes),
    );
    m.insert(
        "query_memory_limit_bytes".to_owned(),
        json!(metrics.query_memory_limit_bytes),
    );
    m.insert(
        "index_representation_bytes".to_owned(),
        json!(idx.representation_bytes),
    );
    m.insert("index_scans".to_owned(), json!(idx.index_scans));
    m.insert("index_candidates".to_owned(), json!(idx.candidates));
    m.insert(
        "index_false_positives".to_owned(),
        json!(idx.false_positives),
    );
    m.insert("lsm_flushes".to_owned(), json!(lsm.flushes));
    m.insert("lsm_flush_bytes".to_owned(), json!(lsm.flush_bytes));
    m.insert("lsm_flush_failures".to_owned(), json!(lsm.flush_failures));
    m.insert("lsm_compactions".to_owned(), json!(lsm.compactions));
    m.insert(
        "lsm_compaction_bytes".to_owned(),
        json!(lsm.compaction_bytes),
    );
    m.insert("lsm_write_amp".to_owned(), json!(write_amp));
    m.insert("lsm_memtable_bytes".to_owned(), json!(lsm.memtable_bytes));
    m.insert(
        "lsm_write_buffer_bytes".to_owned(),
        json!(lsm.write_buffer_bytes),
    );
    m.insert("lsm_stalls".to_owned(), json!(lsm.stalls));
    m.insert("lsm_stall_timeouts".to_owned(), json!(lsm.stall_timeouts));
    m.insert(
        "lsm_stall_ms".to_owned(),
        json!(round3(lsm.stall_nanos as f64 / 1_000_000.0)),
    );
    m.insert("lsm_open_run_files".to_owned(), json!(lsm.open_run_files));
    m.insert("lsm_max_open_runs".to_owned(), json!(lsm.max_open_runs));
    m.insert(
        "lsm_run_file_reopens".to_owned(),
        json!(lsm.run_file_reopens),
    );
    m.insert(
        "lsm_run_file_evictions".to_owned(),
        json!(lsm.run_file_evictions),
    );
    m.insert("lsm_corrupt_trees".to_owned(), json!(lsm.corrupt_trees));
    m.insert(
        "lsm_checkpoint_task_dead".to_owned(),
        json!(lsm.checkpoint_task_dead),
    );
    m.insert(
        "scan_rows_examined".to_owned(),
        json!(lsm.scan.rows_examined),
    );
    m.insert("scan_rows_skipped".to_owned(), json!(lsm.scan.rows_skipped));
    m.insert("zone_map_skip_pct".to_owned(), json!(zone_map_skip_pct));
    serde_json::Value::Object(m)
}
