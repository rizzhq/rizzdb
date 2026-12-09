//! Reproducible Probe D1 benchmark (`MS-0016`): 20k spans + 20k logs + 40k metrics (`80k` total
//! records) ingested through [`OtelStore`] OTLP/HTTP JSON batches, measuring ingest throughput,
//! total / WAL / non-WAL storage density, small-DB WAL footprint, and warm p50 query latencies.

#![allow(clippy::cast_precision_loss)]

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_otel::{LogFilter, OtelConfig, OtelStore, TraceFilter, now_unix_ns};
use serde_json::json;

/// Configuration for [`run_otel_probe`].
#[derive(Clone, Debug)]
pub struct OtelProbeOpts {
    /// Number of spans to ingest (Probe D1 default: 20,000).
    pub spans: usize,
    /// Number of logs to ingest (Probe D1 default: 20,000).
    pub logs: usize,
    /// Number of metric points to ingest (Probe D1 default: 40,000).
    pub metrics: usize,
    /// Records per OTLP/HTTP JSON batch (default: 500).
    pub batch_size: usize,
    /// Number of timed repeats per query for warm p50 (default: 25).
    pub reps: usize,
}

impl Default for OtelProbeOpts {
    fn default() -> Self {
        Self {
            spans: 20_000,
            logs: 20_000,
            metrics: 40_000,
            batch_size: 500,
            reps: 25,
        }
    }
}

/// Measured results of [`run_otel_probe`].
#[derive(Clone, Debug)]
pub struct OtelProbeReport {
    /// Total records ingested (`spans + logs + metrics`).
    pub total_records: usize,
    /// Ingest throughput (`spans/s`, `logs/s`, `metrics/s`).
    pub spans_per_sec: f64,
    /// Logs ingested per second.
    pub logs_per_sec: f64,
    /// Metric data points ingested per second.
    pub metrics_per_sec: f64,
    /// Total on-disk bytes in the data directory after checkpoint + close.
    pub total_disk_bytes: u64,
    /// On-disk WAL bytes in the data directory after checkpoint + close.
    pub wal_disk_bytes: u64,
    /// Non-WAL bytes (`total_disk_bytes - wal_disk_bytes`).
    pub non_wal_bytes: u64,
    /// Non-WAL bytes per ingested record.
    pub non_wal_bytes_per_rec: f64,
    /// WAL bytes of a fresh small (<1k records) OTel DB after checkpoint + close.
    pub small_db_wal_bytes: u64,
    /// Warm p50 query latencies `(name, p50_ms, detail)`.
    pub queries: Vec<(&'static str, f64, String)>,
}

impl OtelProbeReport {
    /// Formats the report as a compact human-readable table.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        let _ = writeln!(
            s,
            "otel-probe: records={} ingest(spans/logs/metrics)={:.0}/{:.0}/{:.0} rec/s",
            self.total_records, self.spans_per_sec, self.logs_per_sec, self.metrics_per_sec,
        );
        let _ = writeln!(
            s,
            "  disk: total={:.2} MiB  wal={:.2} MiB  non_wal={:.2} MiB ({:.1} B/rec)  small_db_wal={:.2} MiB",
            self.total_disk_bytes as f64 / (1024.0 * 1024.0),
            self.wal_disk_bytes as f64 / (1024.0 * 1024.0),
            self.non_wal_bytes as f64 / (1024.0 * 1024.0),
            self.non_wal_bytes_per_rec,
            self.small_db_wal_bytes as f64 / (1024.0 * 1024.0),
        );
        for (name, p50_ms, detail) in &self.queries {
            let _ = writeln!(s, "  {name:<22} p50={p50_ms:>7.3} ms  {detail}");
        }
        s
    }
}

fn dir_bytes(dir: &Path) -> (u64, u64) {
    let mut total = 0u64;
    let mut wal = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                let (t, w) = dir_bytes(&path);
                total += t;
                wal += w;
            } else if let Ok(meta) = e.metadata() {
                let len = meta.len();
                total += len;
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".wal") || name.starts_with("wal") {
                    wal += len;
                }
            }
        }
    }
    (total, wal)
}

fn median_ms(mut samples_ns: Vec<u128>) -> f64 {
    samples_ns.sort_unstable();
    samples_ns[samples_ns.len() / 2] as f64 / 1_000_000.0
}

fn measure_p50<F: FnMut() -> String>(reps: usize, mut f: F) -> (f64, String) {
    let mut last = String::new();
    for _ in 0..3 {
        last = f();
    }
    let mut samples = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        last = f();
        samples.push(t0.elapsed().as_nanos());
    }
    (median_ms(samples), last)
}

const SERVICES: [&str; 4] = ["api-gateway", "catalog-svc", "checkout-svc", "search-svc"];
const ROUTES: [(&str, &str); 8] = [
    ("GET", "/api/products"),
    ("GET", "/api/products/:id"),
    ("GET", "/api/suggest"),
    ("POST", "/api/cart/items"),
    ("POST", "/api/checkout"),
    ("GET", "/api/orders"),
    ("GET", "/api/categories"),
    ("GET", "/api/analytics"),
];

/// Runs the Probe D1 OTel benchmark on `dir` (recreating it cleanly).
#[allow(clippy::too_many_lines)]
pub fn run_otel_probe(dir: &Path, opts: &OtelProbeOpts) -> OtelProbeReport {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create probe dir");
    let main_dir = dir.join("main");
    let small_dir = dir.join("small");
    std::fs::create_dir_all(&main_dir).expect("create main dir");
    std::fs::create_dir_all(&small_dir).expect("create small dir");

    let small_cfg = DatabaseConfig {
        storage: StorageKind::Column,
        ..DatabaseConfig::default()
    };

    // 1. Small-store WAL measurement (<1k records) using default WAL sizing.
    let small_db = Arc::new(Database::create_with(&small_dir, small_cfg).expect("create small"));
    let small_store = OtelStore::new(
        Arc::clone(&small_db),
        OtelConfig {
            retention_secs: 0,
            ..OtelConfig::default()
        },
    )
    .expect("small store");
    let now_ns = now_unix_ns();
    let small_batch = build_spans_batch(now_ns, 0, 200);
    small_store
        .ingest_traces_json(&small_batch)
        .expect("small ingest");
    small_db.checkpoint().expect("small checkpoint");
    drop(small_store);
    Arc::try_unwrap(small_db)
        .ok()
        .expect("unique small db")
        .close()
        .expect("close small db");
    let (_, small_db_wal_bytes) = dir_bytes(&small_dir);

    let mut cfg = DatabaseConfig::embedded();
    cfg.storage = StorageKind::Column;

    // 2. Main 80k-record Probe D1 run.
    let db = Arc::new(Database::create_with(&main_dir, cfg.clone()).expect("create main"));
    let store = OtelStore::new(
        Arc::clone(&db),
        OtelConfig {
            retention_secs: 0,
            data_dir: Some(main_dir.clone()),
            ..OtelConfig::default()
        },
    )
    .expect("init otel store");

    let batch = opts.batch_size.max(1);

    // Pre-build JSON payloads outside the timed ingest window so ingest_traces_json measures
    // OTLP parsing + RizzDB ingest rather than serde_json::json! test-fixture construction.
    let span_batches: Vec<_> = (0..opts.spans)
        .step_by(batch)
        .map(|start| build_spans_batch(now_ns, start, (start + batch).min(opts.spans)))
        .collect();
    let t_spans = Instant::now();
    for p in &span_batches {
        store.ingest_traces_json(p).expect("ingest spans");
    }
    let spans_per_sec = opts.spans as f64 / t_spans.elapsed().as_secs_f64();

    let log_batches: Vec<_> = (0..opts.logs)
        .step_by(batch)
        .map(|start| build_logs_batch(now_ns, start, (start + batch).min(opts.logs)))
        .collect();
    let t_logs = Instant::now();
    for p in &log_batches {
        store.ingest_logs_json(p).expect("ingest logs");
    }
    let logs_per_sec = opts.logs as f64 / t_logs.elapsed().as_secs_f64();

    let metric_batches: Vec<_> = (0..opts.metrics)
        .step_by(batch)
        .map(|start| build_metrics_batch(now_ns, start, (start + batch).min(opts.metrics)))
        .collect();
    let t_metrics = Instant::now();
    for p in &metric_batches {
        store.ingest_metrics_json(p).expect("ingest metrics");
    }
    let metrics_per_sec = opts.metrics as f64 / t_metrics.elapsed().as_secs_f64();

    db.checkpoint().expect("checkpoint main");
    drop(store);
    Arc::try_unwrap(db)
        .ok()
        .expect("unique main db")
        .close()
        .expect("close main db");

    let (total_disk_bytes, wal_disk_bytes) = dir_bytes(&main_dir);
    let non_wal_bytes = total_disk_bytes.saturating_sub(wal_disk_bytes);
    let total_records = opts.spans + opts.logs + opts.metrics;
    let non_wal_bytes_per_rec = non_wal_bytes as f64 / total_records.max(1) as f64;

    // 3. Reopen and measure warm p50 query latencies.
    let db = Arc::new(Database::open_with(&main_dir, cfg).expect("reopen main"));
    let store = OtelStore::new(
        Arc::clone(&db),
        OtelConfig {
            retention_secs: 0,
            data_dir: Some(main_dir),
            ..OtelConfig::default()
        },
    )
    .expect("reopen otel store");

    let mut queries = Vec::new();
    let (p50, detail) = measure_p50(opts.reps, || {
        let ov = store.overview(3600, None).expect("overview");
        format!(
            "reqs={} errs={} spans={} p50={}ms p95={}ms routes={}",
            ov["kpis"]["total_requests"],
            ov["kpis"]["error_requests"],
            ov["kpis"]["total_spans"],
            ov["kpis"]["p50_ms"],
            ov["kpis"]["p95_ms"],
            ov["routes"].as_array().map_or(0, Vec::len),
        )
    });
    queries.push(("overview", p50, detail));

    let err_filter = TraceFilter {
        status: Some("error".to_owned()),
        window_secs: 3600,
        limit: 50,
        ..Default::default()
    };
    let (p50, detail) = measure_p50(opts.reps, || {
        let r = store.list_traces(&err_filter).expect("error_traces");
        format!("traces={}", r["traces"].as_array().map_or(0, Vec::len))
    });
    queries.push(("error_traces", p50, detail));

    let sample_trace_id = format!("{:032x}", (opts.spans / 4).max(1));
    let (p50, detail) = measure_p50(opts.reps, || {
        let r = store.get_trace(&sample_trace_id).expect("trace_by_id");
        format!("spans={}", r["spans"].as_array().map_or(0, Vec::len))
    });
    queries.push(("trace_by_id", p50, detail));

    let log_filter = LogFilter {
        query: Some("timeout".to_owned()),
        window_secs: 3600,
        limit: 100,
        ..Default::default()
    };
    let (p50, detail) = measure_p50(opts.reps, || {
        let r = store.query_logs(&log_filter).expect("logs_search");
        format!("logs={}", r["logs"].as_array().map_or(0, Vec::len))
    });
    queries.push(("logs_search", p50, detail));

    let (p50, detail) = measure_p50(opts.reps, || {
        let r = store
            .query_metrics(Some("http.server.duration"), None, 3600)
            .expect("metrics_rollup");
        format!("points={}", r["series"].as_array().map_or(0, Vec::len))
    });
    queries.push(("metrics_rollup", p50, detail));

    drop(store);
    Arc::try_unwrap(db)
        .ok()
        .expect("unique reopened db")
        .close()
        .expect("close reopened db");

    OtelProbeReport {
        total_records,
        spans_per_sec,
        logs_per_sec,
        metrics_per_sec,
        total_disk_bytes,
        wal_disk_bytes,
        non_wal_bytes,
        non_wal_bytes_per_rec,
        small_db_wal_bytes,
        queries,
    }
}

fn build_spans_batch(now_ns: i64, start: usize, end: usize) -> serde_json::Value {
    let mut spans = Vec::with_capacity(end - start);
    let window_ns: i64 = 1_800_000_000_000; // 30 minutes
    for i in start..end {
        // Pair every root HTTP span (even i) with a DB child span (odd i).
        let trace_num = (i / 2) + 1;
        let is_root = i % 2 == 0;
        let trace_id = format!("{trace_num:032x}");
        let root_span_id = format!("{:016x}", trace_num * 2);
        let span_id = format!("{:016x}", i + 1);
        let start_ns = now_ns - window_ns + (i as i64) * 80_000_000;
        let dur_us = if is_root {
            1_500 + ((trace_num * 7919) % 45_000) as i64
        } else {
            200 + ((trace_num * 3571) % 8_000) as i64
        };
        let end_ns = start_ns + dur_us * 1_000;
        let (method, route) = ROUTES[trace_num % ROUTES.len()];
        let is_err = is_root && (trace_num % 25 == 0);
        let status_code = if is_err { 2 } else { 1 };
        let http_status = if is_err { 500 } else { 200 };
        if is_root {
            spans.push(json!({
                "traceId": trace_id,
                "spanId": root_span_id,
                "name": format!("{method} {route}"),
                "kind": 2,
                "startTimeUnixNano": start_ns.to_string(),
                "endTimeUnixNano": end_ns.to_string(),
                "status": {"code": status_code},
                "attributes": [
                    {"key": "http.request.method", "value": {"stringValue": method}},
                    {"key": "http.route", "value": {"stringValue": route}},
                    {"key": "http.response.status_code", "value": {"intValue": http_status.to_string()}}
                ]
            }));
        } else {
            spans.push(json!({
                "traceId": trace_id,
                "spanId": span_id,
                "parentSpanId": root_span_id,
                "name": "rizzdb.sql",
                "kind": 3,
                "startTimeUnixNano": (start_ns + 100_000).to_string(),
                "endTimeUnixNano": (end_ns + 100_000).to_string(),
                "status": {"code": 1},
                "attributes": [
                    {"key": "db.system", "value": {"stringValue": "rizzdb"}},
                    {"key": "db.statement", "value": {"stringValue": "SELECT id, name, price_cents FROM products WHERE category_id = $1 LIMIT 24"}}
                ]
            }));
        }
    }
    let svc = SERVICES[(start / 500) % SERVICES.len()];
    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [{"key": "service.name", "value": {"stringValue": svc}}]
            },
            "scopeSpans": [{"spans": spans}]
        }]
    })
}

fn build_logs_batch(now_ns: i64, start: usize, end: usize) -> serde_json::Value {
    let mut records = Vec::with_capacity(end - start);
    let window_ns: i64 = 1_800_000_000_000;
    for i in start..end {
        let ts_ns = now_ns - window_ns + (i as i64) * 80_000_000;
        let is_err = i % 20 == 0;
        let body = if is_err {
            format!("upstream timeout on shard {} retry=2", i % 16)
        } else {
            format!(
                "request completed route={} status=200",
                ROUTES[i % ROUTES.len()].1
            )
        };
        records.push(json!({
            "timeUnixNano": ts_ns.to_string(),
            "severityNumber": if is_err { 17 } else { 9 },
            "severityText": if is_err { "ERROR" } else { "INFO" },
            "traceId": format!("{:032x}", (i % 10_000) + 1),
            "spanId": format!("{:016x}", (i % 10_000) * 2 + 2),
            "body": {"stringValue": body},
            "attributes": [
                {"key": "component", "value": {"stringValue": "http"}},
                {"key": "region", "value": {"stringValue": "us-central1"}}
            ]
        }));
    }
    let svc = SERVICES[(start / 500) % SERVICES.len()];
    json!({
        "resourceLogs": [{
            "resource": {
                "attributes": [{"key": "service.name", "value": {"stringValue": svc}}]
            },
            "scopeLogs": [{"logRecords": records}]
        }]
    })
}

fn build_metrics_batch(now_ns: i64, start: usize, end: usize) -> serde_json::Value {
    const NAMES: [&str; 4] = [
        "http.server.duration",
        "rizzdb.block_cache.hit_ratio",
        "process.memory.rss_bytes",
        "rizzdb.wal.bytes_written",
    ];
    let mut by_name: [Vec<serde_json::Value>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let window_ns: i64 = 1_800_000_000_000;
    for i in start..end {
        let ts_ns = now_ns - window_ns + (i as i64) * 40_000_000;
        let m = i % 4;
        let val = match m {
            0 => 4.5 + ((i * 37) % 120) as f64 * 0.25,
            1 => 0.94 + ((i % 50) as f64) * 0.001,
            2 => 92_000_000.0 + ((i % 200) as f64) * 4096.0,
            _ => (i as f64) * 1024.0,
        };
        by_name[m].push(json!({
            "timeUnixNano": ts_ns.to_string(),
            "asDouble": val,
            "attributes": [
                {"key": "host", "value": {"stringValue": "bench-01"}}
            ]
        }));
    }
    let metrics: Vec<_> = NAMES
        .iter()
        .enumerate()
        .map(|(m, name)| {
            json!({
                "name": name,
                "unit": if m == 0 { "ms" } else { "1" },
                "gauge": { "dataPoints": by_name[m] }
            })
        })
        .collect();
    let svc = SERVICES[(start / 500) % SERVICES.len()];
    json!({
        "resourceMetrics": [{
            "resource": {
                "attributes": [{"key": "service.name", "value": {"stringValue": svc}}]
            },
            "scopeMetrics": [{"metrics": metrics}]
        }]
    })
}
