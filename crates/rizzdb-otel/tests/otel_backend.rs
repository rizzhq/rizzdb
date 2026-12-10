//! End-to-end integration tests for `rizzdb-otel`: OTLP/HTTP JSON ingest (`v1/traces`, `v1/logs`,
//! `v1/metrics`), overview/trace/log/metric analytics, TTL retention, persistence across reopen,
//! and Prometheus `/metrics`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_otel::{OtelConfig, OtelHttpServer, OtelStore, now_unix_ns};
use serde_json::{Value, json};

/// Minimal HTTP/1.1 client for local integration tests (avoids pulling `ureq`/TLS into
/// `rizzdb-otel`).
#[allow(clippy::disallowed_methods)]
fn http_request(method: &str, url: &str, body: Option<&[u8]>) -> (u16, String) {
    let rest = url
        .strip_prefix("http://")
        .expect("http:// URL in integration test");
    let (addr, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let mut stream = TcpStream::connect(addr).expect("connect to local otel test server");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let body_bytes = body.unwrap_or(&[]);
    let content_type = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(req.as_bytes()).expect("write req head");
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).expect("write req body");
    }
    stream.flush().expect("flush req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read http response");
    let text = String::from_utf8(raw).expect("utf-8 http response");
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("http response header/body separator");
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, resp_body.to_owned())
}

fn get_text(url: &str) -> String {
    let (status, text) = http_request("GET", url, None);
    assert_eq!(status, 200, "GET {url} failed ({status}): {text}");
    text
}

fn post_json(url: &str, body: &Value) -> Value {
    let payload = body.to_string();
    let (status, text) = http_request("POST", url, Some(payload.as_bytes()));
    assert_eq!(status, 200, "POST {url} failed ({status}): {text}");
    serde_json::from_str(&text).expect("valid json response")
}

fn get_json(url: &str) -> Value {
    let text = get_text(url);
    serde_json::from_str(&text).expect("valid json response")
}

#[test]
fn otlp_http_ingest_analytics_waterfall_retention_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = now_unix_ns();
    let old = now - 7_200_000_000_000; // 2 hours ago

    let trace_ok = "0123456789abcdef0123456789abcdef";
    let trace_err = "fedcba9876543210fedcba9876543210";
    let trace_old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    {
        let assets_dir = tempfile::tempdir().expect("assets tempdir");
        #[allow(clippy::disallowed_methods)]
        {
            std::fs::create_dir_all(assets_dir.path().join("otel")).expect("mkdir otel");
            std::fs::write(
                assets_dir.path().join("otel/styles.css"),
                ".otel-app { color: #222; }\n",
            )
            .expect("write css");
            std::fs::write(
                assets_dir.path().join("otel/app.js"),
                "window.__OTEL_TEST__ = 1;\n",
            )
            .expect("write js");
        }
        let db = Arc::new(
            Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
        );
        let store = Arc::new(
            OtelStore::new(
                db,
                OtelConfig {
                    retention_secs: 0,
                    data_dir: Some(dir.path().to_path_buf()),
                    open_ms: Some(42.5),
                    ..OtelConfig::default()
                },
            )
            .expect("init OtelStore"),
        );
        let srv = OtelHttpServer::bind_with_assets(
            "127.0.0.1:0",
            Arc::clone(&store),
            assets_dir.path().to_path_buf(),
        )
        .expect("bind");
        let base = format!("http://{}", srv.local_addr());

        // 1. Ingest traces (2 fresh, 1 aged) via standard OTLP/HTTP JSON.
        let traces_payload = json!({
            "resourceSpans": [{
                "resource": {
                    "attributes": [{"key": "service.name", "value": {"stringValue": "rizzdb-demo-shop"}}]
                },
                "scopeSpans": [{
                    "spans": [
                        {
                            "traceId": trace_ok,
                            "spanId": "1111111111111111",
                            "name": "GET /api/products",
                            "kind": 2,
                            "startTimeUnixNano": (now - 20_000_000).to_string(),
                            "endTimeUnixNano": (now - 10_000_000).to_string(),
                            "status": {"code": 1},
                            "attributes": [
                                {"key": "http.request.method", "value": {"stringValue": "GET"}},
                                {"key": "url.path", "value": {"stringValue": "/api/products"}},
                                {"key": "http.response.status_code", "value": {"intValue": "200"}}
                            ]
                        },
                        {
                            "traceId": trace_ok,
                            "spanId": "2222222222222222",
                            "parentSpanId": "1111111111111111",
                            "name": "rizzdb.facets",
                            "kind": 3,
                            "startTimeUnixNano": (now - 19_000_000).to_string(),
                            "endTimeUnixNano": (now - 13_000_000).to_string(),
                            "status": {"code": 1},
                            "attributes": [
                                {"key": "db.statement", "value": {"stringValue": "FACETS products category=1"}},
                                {"key": "rizzdb.plan", "value": {"stringValue": "Bitmap idx_products_facets"}}
                            ]
                        },
                        {
                            "traceId": trace_err,
                            "spanId": "3333333333333333",
                            "name": "POST /api/checkout",
                            "kind": 2,
                            "startTimeUnixNano": (now - 5_000_000).to_string(),
                            "endTimeUnixNano": now.to_string(),
                            "status": {"code": 2},
                            "attributes": [
                                {"key": "http.request.method", "value": {"stringValue": "POST"}},
                                {"key": "url.path", "value": {"stringValue": "/api/checkout"}},
                                {"key": "http.response.status_code", "value": {"intValue": "500"}}
                            ]
                        },
                        {
                            "traceId": trace_old,
                            "spanId": "4444444444444444",
                            "name": "GET /api/old",
                            "kind": 2,
                            "startTimeUnixNano": old.to_string(),
                            "endTimeUnixNano": (old + 2_000_000).to_string(),
                            "status": {"code": 1}
                        }
                    ]
                }]
            }]
        });
        let tr_res = post_json(&format!("{base}/v1/traces"), &traces_payload);
        assert_eq!(tr_res["ingested"], 4);

        // 2. Ingest logs (correlated to trace_ok and trace_err, plus 1 aged log).
        let logs_payload = json!({
            "resourceLogs": [{
                "resource": {
                    "attributes": [{"key": "service.name", "value": {"stringValue": "rizzdb-demo-shop"}}]
                },
                "scopeLogs": [{
                    "logRecords": [
                        {
                            "timeUnixNano": (now - 15_000_000).to_string(),
                            "severityNumber": 9,
                            "severityText": "INFO",
                            "traceId": trace_ok,
                            "spanId": "1111111111111111",
                            "body": {"stringValue": "GET /api/products -> 200 (10.0 ms)"},
                            "attributes": [{"key": "http.status", "value": {"intValue": "200"}}]
                        },
                        {
                            "timeUnixNano": (now - 1_000_000).to_string(),
                            "severityNumber": 17,
                            "severityText": "ERROR",
                            "traceId": trace_err,
                            "spanId": "3333333333333333",
                            "body": {"stringValue": "checkout inventory conflict"},
                            "attributes": [{"key": "order.id", "value": {"intValue": "42"}}]
                        },
                        {
                            "timeUnixNano": old.to_string(),
                            "severityNumber": 9,
                            "severityText": "INFO",
                            "body": {"stringValue": "ancient log entry"}
                        }
                    ]
                }]
            }]
        });
        let lg_res = post_json(&format!("{base}/v1/logs"), &logs_payload);
        assert_eq!(lg_res["ingested"], 3);

        // 3. Ingest metrics (gauge + sum + histogram + 1 aged point).
        let metrics_payload = json!({
            "resourceMetrics": [{
                "resource": {
                    "attributes": [{"key": "service.name", "value": {"stringValue": "rizzdb-demo-shop"}}]
                },
                "scopeMetrics": [{
                    "metrics": [
                        {
                            "name": "http.server.duration",
                            "unit": "ms",
                            "histogram": {
                                "dataPoints": [
                                    {
                                        "timeUnixNano": (now - 10_000_000).to_string(),
                                        "count": "2",
                                        "sum": 15.0,
                                        "min": 5.0,
                                        "max": 10.0
                                    },
                                    {
                                        "timeUnixNano": old.to_string(),
                                        "count": "1",
                                        "sum": 99.0
                                    }
                                ]
                            }
                        },
                        {
                            "name": "rizzdb.wal.retained_bytes",
                            "unit": "By",
                            "gauge": {
                                "dataPoints": [
                                    {"timeUnixNano": now.to_string(), "asInt": "65536"}
                                ]
                            }
                        }
                    ]
                }]
            }]
        });
        let mt_res = post_json(&format!("{base}/v1/metrics"), &metrics_payload);
        assert_eq!(mt_res["ingested"], 3);

        // 4. Verify Overview API (1h window excludes aged records).
        let ov = get_json(&format!("{base}/api/otel/overview?window_secs=3600"));
        assert_eq!(ov["kpis"]["total_requests"], 2);
        assert_eq!(ov["kpis"]["error_requests"], 1);
        assert_eq!(ov["kpis"]["db_spans"], 1);
        assert_eq!(ov["kpis"]["total_logs"], 2);
        assert_eq!(ov["kpis"]["error_logs"], 1);
        assert_eq!(ov["kpis"]["total_metrics"], 2);
        assert!(ov["engine"]["wal_appended_bytes"].as_u64().is_some());
        assert!(matches!(
            ov["engine"]["status"].as_str(),
            Some("healthy" | "warning" | "degraded")
        ));
        assert!(ov["engine"]["cache_capacity_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(ov["engine"]["lsm_write_buffer_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(ov["engine"]["lsm_max_open_runs"].as_u64().unwrap_or(0) > 0);
        assert!(ov["engine"]["durability_lag"].as_u64().is_some());
        assert!(ov["engine"]["horizon_lag"].as_u64().is_some());
        assert_eq!(ov["system"]["open_ms"].as_f64(), Some(42.5));
        assert!(ov["system"]["db_total_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(ov["system"]["db_file_count"].as_u64().unwrap_or(0) > 0);
        assert!(
            !ov["system"]["history"]
                .as_array()
                .expect("history")
                .is_empty()
        );
        #[cfg(target_os = "linux")]
        {
            assert!(ov["system"]["rss_bytes"].as_u64().unwrap_or(0) > 0);
            assert!(ov["system"]["memory_limit_bytes"].as_u64().unwrap_or(0) > 0);
            assert!(ov["system"]["disk_total_bytes"].as_u64().unwrap_or(0) > 0);
            assert!(ov["system"]["open_fds"].as_u64().is_some());
            assert!(ov["system"]["max_fds"].as_u64().unwrap_or(0) > 0);
        }

        // 5. Verify Trace Explorer list + Waterfall detail with correlated logs.
        let tr_list = get_json(&format!("{base}/api/otel/traces?window_secs=3600"));
        assert_eq!(tr_list["traces"].as_array().expect("traces").len(), 2);

        let err_list = get_json(&format!(
            "{base}/api/otel/traces?window_secs=3600&status=error"
        ));
        assert_eq!(err_list["traces"].as_array().expect("err traces").len(), 1);
        assert_eq!(err_list["traces"][0]["trace_id"], trace_err);

        let wf = get_json(&format!("{base}/api/otel/traces/{trace_ok}"));
        assert_eq!(wf["spans"].as_array().expect("spans").len(), 2);
        assert_eq!(wf["spans"][1]["db_plan"], "Bitmap idx_products_facets");
        assert_eq!(wf["logs"].as_array().expect("logs").len(), 1);

        // 6. Verify Log Explorer filters.
        let err_logs = get_json(&format!(
            "{base}/api/otel/logs?window_secs=3600&severity=ERROR&q=inventory"
        ));
        assert_eq!(err_logs["logs"].as_array().expect("logs").len(), 1);
        assert_eq!(err_logs["logs"][0]["trace_id"], trace_err);

        // 7. Verify Metrics Explorer.
        let m = get_json(&format!(
            "{base}/api/otel/metrics?window_secs=3600&name=http.server.duration"
        ));
        assert_eq!(m["selected"], "http.server.duration");
        assert_eq!(m["latest"], 7.5);
        assert_eq!(m["metrics"].as_array().expect("metrics").len(), 2);

        // 8. Verify Prometheus /metrics and static UI assets.
        let prom = get_text(&format!("{base}/metrics"));
        assert!(prom.contains("rizzdb_wal_appended_bytes_total"));
        let html = get_text(&format!("{base}/"));
        assert!(html.contains("RizzDB Observability"));
        let css = get_text(&format!("{base}/otel.css"));
        assert!(css.contains(".otel-app"));
        let js = get_text(&format!("{base}/otel.js"));
        assert!(js.contains("__OTEL_TEST__"));

        // 9. Enforce retention (1h cutoff) -> removes the 2h-old span, log, and metric point.
        let ret = post_json(
            &format!("{base}/api/otel/retention"),
            &json!({"retention_secs": 3600}),
        );
        assert_eq!(ret["deleted_spans"], 1);
        assert_eq!(ret["deleted_logs"], 1);
        assert_eq!(ret["deleted_metrics"], 1);

        srv.shutdown();
    }

    // 10. Reopen database and verify persisted telemetry + non-colliding IDs.
    let db2 = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("reopen db"),
    );
    let store2 = OtelStore::new(db2, OtelConfig::default()).expect("reopen store");
    let wf2 = store2.get_trace(trace_ok).expect("get persisted trace");
    assert_eq!(wf2["spans"].as_array().expect("spans").len(), 2);
    let n = store2
        .ingest_logs_json(&json!({
            "resourceLogs": [{
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "svc2"}}]},
                "scopeLogs": [{"logRecords": [{"timeUnixNano": now.to_string(), "body": {"stringValue": "after reopen"}}]}]
            }]
        }))
        .expect("insert after reopen");
    assert_eq!(n, 1);
}

#[test]
fn external_parent_span_id_is_detected_as_entry_point_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = now_unix_ns();
    let trace_id = "deadbeefcafebabe0123456789abcdef";
    let lb_parent_span = "9999999999999999"; // External LB span not stored in otel_spans
    let http_span = "aaaa1111bbbb2222";
    let db_span = "cccc3333dddd4444";

    let db = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
    );
    let store = OtelStore::new(db, OtelConfig::default()).expect("init OtelStore");

    let payload = json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [{"key": "service.name", "value": {"stringValue": "rizzdb-demo-shop"}}]
            },
            "scopeSpans": [{
                "spans": [
                    {
                        "traceId": trace_id,
                        "spanId": http_span,
                        "parentSpanId": lb_parent_span,
                        "name": "GET /api/products",
                        "kind": 2,
                        "startTimeUnixNano": (now - 15_000_000).to_string(),
                        "endTimeUnixNano": (now - 3_000_000).to_string(),
                        "status": {"code": 1},
                        "attributes": [
                            {"key": "http.request.method", "value": {"stringValue": "GET"}},
                            {"key": "http.route", "value": {"stringValue": "/api/products"}},
                            {"key": "http.response.status_code", "value": {"intValue": "200"}}
                        ]
                    },
                    {
                        "traceId": trace_id,
                        "spanId": db_span,
                        "parentSpanId": http_span,
                        "name": "rizzdb.sql",
                        "kind": 3,
                        "startTimeUnixNano": (now - 14_000_000).to_string(),
                        "endTimeUnixNano": (now - 9_000_000).to_string(),
                        "status": {"code": 1},
                        "attributes": [
                            {"key": "db.system", "value": {"stringValue": "rizzdb"}},
                            {"key": "db.statement", "value": {"stringValue": "SELECT * FROM products LIMIT 24"}}
                        ]
                    }
                ]
            }]
        }]
    });
    assert_eq!(store.ingest_traces_json(&payload).expect("ingest"), 2);

    let ov = store.overview(3600, None).expect("overview");
    assert_eq!(ov["kpis"]["total_requests"], 1);
    assert_eq!(ov["kpis"]["error_requests"], 0);
    assert_eq!(ov["kpis"]["db_spans"], 1);
    let routes = ov["routes"].as_array().expect("routes");
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["route"], "GET /api/products");
    let active_buckets: usize = ov["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .filter(|b| b["requests"].as_u64().unwrap_or(0) > 0)
        .count();
    assert!(
        active_buckets >= 1,
        "expected at least one populated chart bucket"
    );

    let list = store
        .list_traces(&rizzdb_otel::TraceFilter {
            window_secs: 3600,
            limit: 20,
            ..Default::default()
        })
        .expect("list_traces");
    let traces = list["traces"].as_array().expect("traces");
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0]["name"], "GET /api/products");
    assert_eq!(traces[0]["route"], "GET /api/products");
    assert_eq!(traces[0]["span_count"], 2);
    assert_eq!(traces[0]["db_span_count"], 1);
    let dur_ms = traces[0]["duration_ms"].as_f64().expect("duration_ms");
    assert!(
        (dur_ms - 12.0).abs() < 0.1,
        "expected HTTP span full duration (~12ms), got {dur_ms}"
    );
}

#[test]
fn filtered_trace_search_matches_overview_route_across_full_scan_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
    );
    let store = OtelStore::new(
        db,
        OtelConfig {
            retention_secs: 0,
            max_scan_rows: 2000,
            ..OtelConfig::default()
        },
    )
    .expect("init OtelStore");
    let now = now_unix_ns();

    // Older target trace whose span name omits the HTTP method ("/api/admin/dashboard"),
    // so Overview formats its route as "GET /api/admin/dashboard".
    let mut spans = vec![json!({
        "traceId": "deadbeef000000000000000000000001",
        "spanId": "1111111111111111",
        "name": "/api/admin/dashboard",
        "kind": 2,
        "startTimeUnixNano": (now - 1_000_000_000).to_string(),
        "endTimeUnixNano": (now - 990_000_000).to_string(),
        "status": {"code": 1},
        "attributes": [
            {"key": "http.request.method", "value": {"stringValue": "GET"}},
            {"key": "http.route", "value": {"stringValue": "/api/admin/dashboard"}},
            {"key": "http.response.status_code", "value": {"intValue": "200"}}
        ]
    })];
    // Add 600 newer noise spans so limit=20 * 20 = 400 (clamped to 500) would miss the target
    // if filtered queries did not use max_scan_rows.
    for i in 0..600u64 {
        let t = now - ((600 - i) as i64) * 1_000_000;
        spans.push(json!({
            "traceId": format!("{:032x}", i + 10),
            "spanId": format!("{:016x}", i + 10),
            "name": "GET /api/health",
            "kind": 2,
            "startTimeUnixNano": t.to_string(),
            "endTimeUnixNano": (t + 500_000).to_string(),
            "status": {"code": 1},
            "attributes": [
                {"key": "http.request.method", "value": {"stringValue": "GET"}},
                {"key": "http.route", "value": {"stringValue": "/api/health"}},
                {"key": "http.response.status_code", "value": {"intValue": "200"}}
            ]
        }));
    }
    let payload = json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [{"key": "service.name", "value": {"stringValue": "rizzdb-demo-shop"}}]
            },
            "scopeSpans": [{"spans": spans}]
        }]
    });
    assert_eq!(store.ingest_traces_json(&payload).expect("ingest"), 601);

    let ov = store.overview(3600, None).expect("overview");
    let routes = ov["routes"].as_array().expect("routes");
    assert!(
        routes
            .iter()
            .any(|r| r["route"] == "GET /api/admin/dashboard"),
        "expected Overview route 'GET /api/admin/dashboard': {routes:?}"
    );

    let list = store
        .list_traces(&rizzdb_otel::TraceFilter {
            query: Some("GET /api/admin/dashboard".to_owned()),
            window_secs: 3600,
            limit: 20,
            ..Default::default()
        })
        .expect("list_traces");
    let traces = list["traces"].as_array().expect("traces");
    assert_eq!(
        traces.len(),
        1,
        "expected filtered query to find target trace: {list}"
    );
    assert_eq!(traces[0]["trace_id"], "deadbeef000000000000000000000001");
}

#[test]
fn missing_assets_directory_returns_503_fallback_while_api_stays_up() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_assets = dir.path().join("nonexistent-assets");
    let db = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
    );
    let store = Arc::new(
        OtelStore::new(
            db,
            OtelConfig {
                retention_secs: 0,
                ..OtelConfig::default()
            },
        )
        .expect("init OtelStore"),
    );
    let srv = OtelHttpServer::bind_with_assets("127.0.0.1:0", Arc::clone(&store), missing_assets)
        .expect("bind");
    let base = format!("http://{}", srv.local_addr());

    for ui_path in ["/", "/otel.css", "/otel.js"] {
        let (status, body) = http_request("GET", &format!("{base}{ui_path}"), None);
        assert_eq!(status, 503, "expected 503 for {ui_path}");
        assert!(
            body.contains("npm run build") && body.contains("RIZZDB_ASSETS_DIR"),
            "expected actionable fallback message on {ui_path}, got: {body}"
        );
    }

    let health = get_json(&format!("{base}/api/otel/health"));
    assert_eq!(health["status"], "ok");
    let prom = get_text(&format!("{base}/metrics"));
    assert!(prom.contains("rizzdb_wal_appended_bytes_total"));

    srv.shutdown();
}

#[test]
fn sql_pushed_overview_and_metrics_match_exact_reference() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
    );
    let store = OtelStore::new(
        db,
        OtelConfig {
            retention_secs: 0,
            ..OtelConfig::default()
        },
    )
    .expect("init OtelStore");

    let now = now_unix_ns();
    // Seed 2 services with root spans, external-parent SERVER spans, DB child spans, and errors
    // spanning 0.5 ms to 500 ms.
    let mut svc_a_spans = Vec::new();
    let mut svc_b_spans = Vec::new();
    let mut all_root_us = Vec::new();
    let mut a_root_us = Vec::new();
    let mut db_us_total = 0i64;
    let mut db_count = 0u64;
    let mut err_total = 0u64;

    for i in 0..80u64 {
        let trace_id = format!("{:032x}", i + 1);
        let root_id = format!("{:016x}", i * 2 + 1);
        let db_id = format!("{:016x}", i * 2 + 2);
        let start = now - ((80 - i) as i64) * 5_000_000_000;
        let dur_us = 500 + (i as i64) * 5_000; // 0.5 ms .. 395.5 ms
        let is_err = i % 10 == 0;
        if is_err {
            err_total += 1;
        }
        let is_a = i % 2 == 0;
        all_root_us.push(dur_us);
        if is_a {
            a_root_us.push(dur_us);
        }
        let route = if is_a { "/api/items" } else { "/api/checkout" };
        let method = if is_a { "GET" } else { "POST" };
        // Give every 4th span an external LB parentSpanId (kind=2 SERVER) to verify entry detection.
        let parent = if i % 4 == 0 { "ffffffffffffffff" } else { "" };
        let root_span = json!({
            "traceId": trace_id,
            "spanId": root_id,
            "parentSpanId": parent,
            "name": format!("{method} {route}"),
            "kind": 2,
            "startTimeUnixNano": start.to_string(),
            "endTimeUnixNano": (start + dur_us * 1_000).to_string(),
            "status": {"code": if is_err { 2 } else { 1 }},
            "attributes": [
                {"key": "http.request.method", "value": {"stringValue": method}},
                {"key": "http.route", "value": {"stringValue": route}},
                {"key": "http.response.status_code", "value": {"intValue": if is_err { "500" } else { "200" }}}
            ]
        });
        let db_dur = 400 + (i as i64 % 5) * 200;
        db_us_total += db_dur;
        db_count += 1;
        let db_span = json!({
            "traceId": trace_id,
            "spanId": db_id,
            "parentSpanId": root_id,
            "name": "rizzdb.query",
            "kind": 3,
            "startTimeUnixNano": (start + 50_000).to_string(),
            "endTimeUnixNano": (start + 50_000 + db_dur * 1_000).to_string(),
            "status": {"code": 1},
            "attributes": [{"key": "db.system", "value": {"stringValue": "rizzdb"}}]
        });
        if is_a {
            svc_a_spans.push(root_span);
            svc_a_spans.push(db_span);
        } else {
            svc_b_spans.push(root_span);
            svc_b_spans.push(db_span);
        }
    }
    let traces_payload = json!({
        "resourceSpans": [
            {
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "svc-a"}}]},
                "scopeSpans": [{"spans": svc_a_spans}]
            },
            {
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "svc-b"}}]},
                "scopeSpans": [{"spans": svc_b_spans}]
            }
        ]
    });
    assert_eq!(
        store.ingest_traces_json(&traces_payload).expect("ingest"),
        160
    );

    let ov = store.overview(3600, None).expect("overview all");
    assert_eq!(ov["kpis"]["total_spans"], 160);
    assert_eq!(ov["kpis"]["total_requests"], 80);
    assert_eq!(ov["kpis"]["error_requests"], err_total);
    assert_eq!(ov["kpis"]["db_spans"], db_count);
    let expected_avg_ms = (all_root_us.iter().sum::<i64>() as f64 / 1_000.0) / 80.0;
    let got_avg_ms = ov["kpis"]["avg_ms"].as_f64().expect("avg_ms");
    assert!(
        (got_avg_ms - expected_avg_ms).abs() < 0.01,
        "avg_ms mismatch: got {got_avg_ms}, expected {expected_avg_ms}"
    );
    let expected_db_ms = (db_us_total as f64 / 1_000.0) / db_count as f64;
    let got_db_ms = ov["kpis"]["avg_db_ms"].as_f64().expect("avg_db_ms");
    assert!(
        (got_db_ms - expected_db_ms).abs() < 0.01,
        "avg_db_ms mismatch: got {got_db_ms}, expected {expected_db_ms}"
    );
    // Quantile accuracy within 10% of exact sorted median and p95.
    all_root_us.sort_unstable();
    let exact_p50 = all_root_us[40] as f64 / 1_000.0;
    let exact_p95 = all_root_us[75] as f64 / 1_000.0;
    let got_p50 = ov["kpis"]["p50_ms"].as_f64().expect("p50_ms");
    let got_p95 = ov["kpis"]["p95_ms"].as_f64().expect("p95_ms");
    assert!(
        (got_p50 - exact_p50).abs() / exact_p50 < 0.10,
        "p50 out of tolerance: got {got_p50}, exact {exact_p50}"
    );
    assert!(
        (got_p95 - exact_p95).abs() / exact_p95 < 0.10,
        "p95 out of tolerance: got {got_p95}, exact {exact_p95}"
    );
    // Bucket totals must sum exactly to total_requests and error_requests.
    let buckets = ov["buckets"].as_array().expect("buckets");
    let b_reqs: u64 = buckets
        .iter()
        .map(|b| b["requests"].as_u64().unwrap_or(0))
        .sum();
    let b_errs: u64 = buckets
        .iter()
        .map(|b| b["errors"].as_u64().unwrap_or(0))
        .sum();
    assert_eq!(b_reqs, 80);
    assert_eq!(b_errs, err_total);

    // Filtered by service = "svc-a": exact 40 requests, 80 spans, 1 route.
    let ov_a = store.overview(3600, Some("svc-a")).expect("overview svc-a");
    assert_eq!(ov_a["kpis"]["total_spans"], 80);
    assert_eq!(ov_a["kpis"]["total_requests"], 40);
    assert_eq!(ov_a["routes"].as_array().expect("routes").len(), 1);
    assert_eq!(ov_a["routes"][0]["route"], "GET /api/items");

    // Error trace fast path returns exact error traces with their DB child spans attached.
    let err_list = store
        .list_traces(&rizzdb_otel::TraceFilter {
            status: Some("error".to_owned()),
            window_secs: 3600,
            limit: 20,
            ..Default::default()
        })
        .expect("list error traces");
    let err_traces = err_list["traces"].as_array().expect("traces");
    assert_eq!(err_traces.len() as u64, err_total);
    assert!(
        err_traces.iter().all(|t| t["db_span_count"] == 1),
        "each error trace must include its child DB span: {err_traces:?}"
    );
}

#[test]
fn otlp_ingest_supports_both_sync_and_async_durability() {
    for durability in [rizzdb::Durability::Sync, rizzdb::Durability::Async] {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(
            Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("create"),
        );
        let store = OtelStore::new(
            Arc::clone(&db),
            OtelConfig {
                retention_secs: 0,
                durability,
                ..OtelConfig::default()
            },
        )
        .expect("init store");
        let now_ns = now_unix_ns();
        assert_eq!(
            store
                .ingest_traces_json(&json!({
                    "resourceSpans": [{
                        "resource": { "attributes": [{"key": "service.name", "value": {"stringValue": "dur-svc"}}] },
                        "scopeSpans": [{
                            "spans": [{
                                "traceId": "00112233445566778899aabbccddeeff",
                                "spanId": "1122334455667788",
                                "name": "GET /health",
                                "kind": 2,
                                "startTimeUnixNano": (now_ns - 5_000_000).to_string(),
                                "endTimeUnixNano": now_ns.to_string(),
                                "attributes": [
                                    {"key": "http.request.method", "value": {"stringValue": "GET"}},
                                    {"key": "http.route", "value": {"stringValue": "/health"}},
                                    {"key": "http.response.status_code", "value": {"intValue": "200"}}
                                ]
                            }]
                        }]
                    }]
                }))
                .expect("ingest traces"),
            1
        );
        assert_eq!(
            store
                .ingest_logs_json(&json!({
                    "resourceLogs": [{
                        "resource": { "attributes": [{"key": "service.name", "value": {"stringValue": "dur-svc"}}] },
                        "scopeLogs": [{
                            "logRecords": [{
                                "timeUnixNano": now_ns.to_string(),
                                "severityNumber": 9,
                                "severityText": "INFO",
                                "body": {"stringValue": "ready"}
                            }]
                        }]
                    }]
                }))
                .expect("ingest logs"),
            1
        );
        drop(store);
        Arc::try_unwrap(db)
            .ok()
            .expect("unique db")
            .close()
            .expect("close");

        let reopened = Arc::new(
            Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("reopen"),
        );
        let store2 = OtelStore::new(
            Arc::clone(&reopened),
            OtelConfig {
                retention_secs: 0,
                durability,
                ..OtelConfig::default()
            },
        )
        .expect("reopen store");
        let ov = store2.overview(3600, None).expect("overview");
        assert_eq!(ov["kpis"]["total_spans"], 1);
        assert_eq!(ov["kpis"]["total_logs"], 1);
        assert_eq!(ov["routes"][0]["route"], "GET /health");
    }
}

#[test]
fn query_logs_pushes_service_severity_and_fts_into_sql_without_truncation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = now_unix_ns();
    let db = Arc::new(
        Database::open_or_create(dir.path(), DatabaseConfig::embedded()).expect("open db"),
    );
    // Deliberately tiny max_scan_rows (50) — old implementation truncated at max_scan_rows before
    // filtering service/severity/query in Rust.
    let store = OtelStore::new(
        Arc::clone(&db),
        OtelConfig {
            retention_secs: 0,
            max_scan_rows: 50,
            ..OtelConfig::default()
        },
    )
    .expect("init OtelStore");

    // 1. Insert 1 older ERROR log in service "payments" with unique token "needle_timeout".
    store
        .ingest_logs_json(&json!({
            "resourceLogs": [{
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "payments"}}]},
                "scopeLogs": [{
                    "logRecords": [{
                        "timeUnixNano": (now - 10_000_000_000i64).to_string(),
                        "severityNumber": 17,
                        "severityText": "ERROR",
                        "body": {"stringValue": "gateway needle_timeout during capture"}
                    }]
                }]
            }]
        }))
        .expect("ingest old error");

    // 2. Bury it under 600 newer INFO logs (> 10x max_scan_rows and > default 500 floor).
    let info_records: Vec<serde_json::Value> = (0..600i64)
        .map(|i| {
            json!({
                "timeUnixNano": (now - 5_000_000_000i64 + i * 1_000_000).to_string(),
                "severityNumber": 9,
                "severityText": "INFO",
                "body": {"stringValue": format!("heartbeat ok #{i}")}
            })
        })
        .collect();
    store
        .ingest_logs_json(&json!({
            "resourceLogs": [{
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "frontend"}}]},
                "scopeLogs": [{"logRecords": info_records}]
            }]
        }))
        .expect("ingest newer info logs");

    // 3. Filtering by service + severity MUST find the buried ERROR log via SQL/bitmap pushdown.
    let by_svc_sev = store
        .query_logs(&rizzdb_otel::LogFilter {
            service: Some("payments".to_owned()),
            severity: Some("ERROR".to_owned()),
            window_secs: 3600,
            limit: 10,
            ..Default::default()
        })
        .expect("query_logs by svc+sev");
    let logs = by_svc_sev["logs"].as_array().expect("logs array");
    assert_eq!(logs.len(), 1, "buried ERROR log must not be truncated");
    assert_eq!(logs[0]["service"], "payments");
    assert_eq!(logs[0]["severity"], "ERROR");

    // 4. Filtering by FTS query MUST find the buried log via idx_otel_logs_fts pushdown.
    let by_fts = store
        .query_logs(&rizzdb_otel::LogFilter {
            query: Some("needle_timeout".to_owned()),
            window_secs: 3600,
            limit: 10,
            ..Default::default()
        })
        .expect("query_logs by fts");
    let fts_logs = by_fts["logs"].as_array().expect("fts logs array");
    assert_eq!(fts_logs.len(), 1, "buried FTS log must not be truncated");
    assert_eq!(fts_logs[0]["body"], "gateway needle_timeout during capture");
}
