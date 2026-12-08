//! End-to-end integration tests for `rizzdb-otel`: OTLP/HTTP JSON ingest (`v1/traces`, `v1/logs`,
//! `v1/metrics`), overview/trace/log/metric analytics, TTL retention, persistence across reopen,
//! and Prometheus `/metrics`.

use std::sync::Arc;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_otel::{OtelConfig, OtelHttpServer, OtelStore, now_unix_ns};
use serde_json::{Value, json};

fn post_json(url: &str, body: &Value) -> Value {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut resp = agent
        .post(url)
        .header("content-type", "application/json")
        .send(body.to_string().as_bytes())
        .expect("POST ok");
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().expect("read body");
    assert_eq!(status, 200, "POST {url} failed ({status}): {text}");
    serde_json::from_str(&text).expect("valid json response")
}

fn get_json(url: &str) -> Value {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut resp = agent.get(url).call().expect("GET ok");
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().expect("read body");
    assert_eq!(status, 200, "GET {url} failed ({status}): {text}");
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
            Database::open_or_create(dir.path(), DatabaseConfig::default()).expect("open db"),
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
        let prom = ureq::get(&format!("{base}/metrics"))
            .call()
            .expect("GET /metrics")
            .body_mut()
            .read_to_string()
            .expect("prom text");
        assert!(prom.contains("rizzdb_wal_appended_bytes_total"));
        let html = ureq::get(&format!("{base}/"))
            .call()
            .expect("GET /")
            .body_mut()
            .read_to_string()
            .expect("html");
        assert!(html.contains("RizzDB Observability"));
        let css = ureq::get(&format!("{base}/otel.css"))
            .call()
            .expect("GET /otel.css")
            .body_mut()
            .read_to_string()
            .expect("css");
        assert!(css.contains(".otel-app"));
        let js = ureq::get(&format!("{base}/otel.js"))
            .call()
            .expect("GET /otel.js")
            .body_mut()
            .read_to_string()
            .expect("js");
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
        Database::open_or_create(dir.path(), DatabaseConfig::default()).expect("reopen db"),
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

    let db =
        Arc::new(Database::open_or_create(dir.path(), DatabaseConfig::default()).expect("open db"));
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
    let db =
        Arc::new(Database::open_or_create(dir.path(), DatabaseConfig::default()).expect("open db"));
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
    let db =
        Arc::new(Database::open_or_create(dir.path(), DatabaseConfig::default()).expect("open db"));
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

    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    for ui_path in ["/", "/otel.css", "/otel.js"] {
        let mut resp = agent
            .get(&format!("{base}{ui_path}"))
            .call()
            .expect("request");
        assert_eq!(resp.status(), 503, "expected 503 for {ui_path}");
        let body = resp.body_mut().read_to_string().expect("read body");
        assert!(
            body.contains("npm run build") && body.contains("RIZZDB_ASSETS_DIR"),
            "expected actionable fallback message on {ui_path}, got: {body}"
        );
    }

    drop(agent);

    let health = get_json(&format!("{base}/api/otel/health"));
    assert_eq!(health["status"], "ok");
    let prom = ureq::get(&format!("{base}/metrics"))
        .call()
        .expect("GET /metrics")
        .body_mut()
        .read_to_string()
        .expect("prom text");
    assert!(prom.contains("rizzdb_wal_appended_bytes_total"));

    srv.shutdown();
}
