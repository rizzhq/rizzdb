//! Integration tests proving `demo/shop` persists OpenTelemetry traces, SQL spans, logs, and
//! metrics in column-primary RizzDB tables over `pgwire` (surviving web-tier restarts), supports
//! `FULLTEXT` log search, accepts OTLP/HTTP JSON ingest (`/v1/{traces,logs,metrics}`), enforces
//! the 128 KiB public OTLP payload cap, and runs token-guarded TTL retention.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;

use rizzdb_demo_shop::otel_pg::{MAX_PUBLIC_OTLP_BYTES, now_unix_ns};
use rizzdb_demo_shop::pg_pool::PgConfig;
use rizzdb_demo_shop::pg_shop::{PgDemoHttpServer, PgShopApp};
use rizzdb_demo_shop::seed::{Scale, ensure_extended_seed, seed_database};
use rizzdb_server::{Server, ServerConfig};
use serde_json::json;

const ADMIN_TOKEN: &str = "otel-retention-secret";

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

fn read_json(mut resp: ureq::http::Response<ureq::Body>) -> (u16, serde_json::Value) {
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap();
    let val = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid JSON ({e}) for status {status}: {text}"));
    (status, val)
}

#[test]
fn otel_persists_across_web_restart_supports_fts_otlp_ingest_and_retention_over_pgwire() {
    let db = rizzdb::Database::in_memory().unwrap();
    let _ = seed_database(&db, Scale::Tiny).unwrap();
    ensure_extended_seed(&db).unwrap();
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let pg_addr = srv.local_addr();
    let metrics_url = format!("http://{}/metrics", srv.metrics_addr().unwrap());
    let db_url = format!(
        "postgres://rizzdb@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let assets_dir = tempfile::tempdir().unwrap();
    let http = agent();

    // 1. First PgShopApp instance handles storefront requests and flushes OTel telemetry to RizzDB.
    {
        let app = Arc::new(
            PgShopApp::connect(
                PgConfig::parse_url(&db_url).unwrap(),
                Some(metrics_url.clone()),
            )
            .unwrap(),
        );
        let web = PgDemoHttpServer::bind_with_options(
            "127.0.0.1:0",
            Arc::clone(&app),
            assets_dir.path().to_path_buf(),
            Some(ADMIN_TOKEN.to_owned()),
        )
        .unwrap();
        let base = format!("http://{}", web.local_addr());

        let (st, _) = read_json(
            http.get(&format!("{base}/api/products?limit=5"))
                .call()
                .unwrap(),
        );
        assert_eq!(st, 200);
        let (st, _) = read_json(http.get(&format!("{base}/api/categories")).call().unwrap());
        assert_eq!(st, 200);
        app.flush_otel();
        drop(web);
        drop(app);
    }

    // 2. Brand-new PgShopApp instance (simulating Cloud Run restart) still reads persisted traces
    //    and logs from RizzDB's column-primary `otel_*` tables!
    let app2 = Arc::new(
        PgShopApp::connect(PgConfig::parse_url(&db_url).unwrap(), Some(metrics_url)).unwrap(),
    );
    let web2 = PgDemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        Arc::clone(&app2),
        assets_dir.path().to_path_buf(),
        Some(ADMIN_TOKEN.to_owned()),
    )
    .unwrap();
    let base = format!("http://{}", web2.local_addr());

    let (st, health) = read_json(http.get(&format!("{base}/api/otel/health")).call().unwrap());
    assert_eq!(st, 200);
    assert_eq!(health["storage"], "rizzdb-column");

    let (st, overview) = read_json(
        http.get(&format!("{base}/api/otel/overview?window_secs=900"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(overview["storage"], "rizzdb-column");
    assert!(
        overview["kpis"]["total_requests"].as_u64().unwrap() >= 2,
        "persisted requests should survive PgShopApp restart: {overview}"
    );
    assert!(overview["kpis"]["db_spans"].as_u64().unwrap() >= 2);

    let (st, traces) = read_json(
        http.get(&format!("{base}/api/otel/traces?window_secs=900&limit=10"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    let first_tid = traces["traces"][0]["trace_id"].as_str().unwrap().to_owned();
    let (st, detail) = read_json(
        http.get(&format!("{base}/api/otel/traces/{first_tid}"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert!(detail["spans"].as_array().unwrap().len() >= 2);

    // 3. Standard OTLP/HTTP JSON ingest (`/v1/traces`, `/v1/logs`, `/v1/metrics`) + 413 cap.
    let now_ns = now_unix_ns();
    let otlp_trace = json!({
        "resourceSpans": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout-worker" } }] },
            "scopeSpans": [{
                "spans": [{
                    "traceId": "deadbeef00112233445566778899aabb",
                    "spanId": "1122334455667788",
                    "name": "POST /worker/charge",
                    "kind": 2,
                    "startTimeUnixNano": now_ns.to_string(),
                    "endTimeUnixNano": (now_ns + 4_500_000).to_string(),
                    "status": { "code": 1 },
                    "attributes": [
                        { "key": "http.method", "value": { "stringValue": "POST" } },
                        { "key": "http.route", "value": { "stringValue": "/worker/charge" } },
                        { "key": "http.status_code", "value": { "intValue": 200 } }
                    ]
                }]
            }]
        }]
    });
    let (st, tr_acc) = read_json(
        http.post(&format!("{base}/v1/traces"))
            .header("Content-Type", "application/json")
            .send(otlp_trace.to_string())
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(tr_acc["accepted"], 1);

    let otlp_log = json!({
        "resourceLogs": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout-worker" } }] },
            "scopeLogs": [{
                "logRecords": [{
                    "timeUnixNano": now_ns.to_string(),
                    "severityNumber": 17,
                    "severityText": "ERROR",
                    "traceId": "deadbeef00112233445566778899aabb",
                    "spanId": "1122334455667788",
                    "body": { "stringValue": "payment gateway timeout during sapphire checkout" }
                }]
            }]
        }]
    });
    let (st, lg_acc) = read_json(
        http.post(&format!("{base}/v1/logs"))
            .header("Content-Type", "application/json")
            .send(otlp_log.to_string())
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(lg_acc["accepted"], 1);

    let otlp_metric = json!({
        "resourceMetrics": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout-worker" } }] },
            "scopeMetrics": [{
                "metrics": [{
                    "name": "checkout.latency_ms",
                    "unit": "ms",
                    "gauge": {
                        "dataPoints": [{
                            "timeUnixNano": now_ns.to_string(),
                            "asDouble": 12.5
                        }]
                    }
                }]
            }]
        }]
    });
    let (st, mt_acc) = read_json(
        http.post(&format!("{base}/v1/metrics"))
            .header("Content-Type", "application/json")
            .send(otlp_metric.to_string())
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(mt_acc["accepted"], 1);

    // Oversized OTLP payload returns 413 Payload Too Large.
    let huge = "x".repeat(MAX_PUBLIC_OTLP_BYTES + 16);
    let (st, _) = read_json(
        http.post(&format!("{base}/v1/logs"))
            .header("Content-Type", "application/json")
            .send(huge)
            .unwrap(),
    );
    assert_eq!(st, 413);

    // 4. FULLTEXT log search (`fts_match`) finds the ingested log by keyword, and `/api/otel/metrics`
    //    returns the persisted metric point.
    let (st, fts_logs) = read_json(
        http.get(&format!("{base}/api/otel/logs?q=sapphire&severity=ERROR"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(fts_logs["logs"].as_array().unwrap().len(), 1);
    assert_eq!(fts_logs["logs"][0]["service"], "checkout-worker");

    let (st, mets) = read_json(
        http.get(&format!("{base}/api/otel/metrics?name=checkout.latency_ms"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(mets["metrics"].as_array().unwrap().len(), 1);

    // 5. Retention sweep requires admin token and removes older rows when authorized.
    let (st, _) = read_json(
        http.post(&format!("{base}/api/otel/retention"))
            .header("Content-Type", "application/json")
            .send(json!({ "cutoff_ns": now_ns + 1_000_000_000 }).to_string())
            .unwrap(),
    );
    assert_eq!(st, 403);

    let (st, ret) = read_json(
        http.post(&format!("{base}/api/otel/retention"))
            .header("Content-Type", "application/json")
            .header("X-Admin-Token", ADMIN_TOKEN)
            .send(json!({ "cutoff_ns": now_ns + 60_000_000_000i64 }).to_string())
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert!(ret["deleted_spans"].as_u64().unwrap() >= 3);
    assert!(ret["deleted_logs"].as_u64().unwrap() >= 3);
    assert!(ret["deleted_metrics"].as_u64().unwrap() >= 1);
}

#[test]
fn otel_overview_populates_system_and_storage_metrics_from_server() {
    let data_dir = tempfile::tempdir().unwrap();
    let db = rizzdb::Database::open_or_create(data_dir.path(), rizzdb::DatabaseConfig::embedded())
        .unwrap();
    db.execute("CREATE TABLE probe (id BIGINT PRIMARY KEY, body TEXT)")
        .unwrap();
    db.execute("INSERT INTO probe VALUES (1, 'ok')").unwrap();
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            data_dir: Some(data_dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let pg_addr = srv.local_addr();
    let metrics_url = format!("http://{}/metrics", srv.metrics_addr().unwrap());
    let db_url = format!(
        "postgres://rizzdb@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let assets_dir = tempfile::tempdir().unwrap();
    let app = Arc::new(PgShopApp::new_lazy(
        PgConfig::parse_url(&db_url).unwrap(),
        Some(metrics_url),
    ));
    let web = PgDemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        Arc::clone(&app),
        assets_dir.path().to_path_buf(),
        Some(ADMIN_TOKEN.to_owned()),
    )
    .unwrap();
    let base = format!("http://{}", web.local_addr());
    let http = agent();

    // First overview call seeds the client-side CPU rate baseline.
    let (st, ov1) = read_json(
        http.get(&format!("{base}/api/otel/overview?window_secs=900"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    assert_eq!(ov1["server_metrics_reachable"], true);
    assert_eq!(ov1["engine"]["status"], "healthy");
    assert!(ov1["engine"]["visible_ts"].as_u64().unwrap() > 0);
    assert!(ov1["engine"]["retention_budget_bytes"].as_u64().unwrap() > 0);

    let sys1 = &ov1["system"];
    assert!(sys1.is_object(), "expected overview.system object: {ov1}");
    assert!(sys1["cpu_count"].as_f64().unwrap() > 0.0);
    assert!(sys1["db_total_bytes"].as_u64().unwrap() > 0);
    assert!(sys1["db_file_count"].as_u64().unwrap() > 0);
    assert!(!sys1["history"].as_array().unwrap().is_empty());

    // Wait > 60 ms and poll again so CPU delta % is computed from process_cpu_* counters.
    std::thread::sleep(std::time::Duration::from_millis(75));
    let (st, ov2) = read_json(
        http.get(&format!("{base}/api/otel/overview?window_secs=900"))
            .call()
            .unwrap(),
    );
    assert_eq!(st, 200);
    let sys2 = &ov2["system"];
    #[cfg(target_os = "linux")]
    {
        assert!(sys2["cpu_utilization_pct"].as_f64().is_some(), "{sys2}");
        assert!(sys2["cpu_user_pct"].as_f64().is_some(), "{sys2}");
        assert!(sys2["cpu_sys_pct"].as_f64().is_some(), "{sys2}");
        assert!(sys2["rss_bytes"].as_u64().unwrap() > 0, "{sys2}");
        assert!(sys2["memory_limit_bytes"].as_u64().unwrap() > 0, "{sys2}");
        assert!(sys2["disk_total_bytes"].as_u64().unwrap() > 0, "{sys2}");
        assert!(sys2["open_fds"].as_u64().unwrap() > 0, "{sys2}");
        assert!(sys2["max_fds"].as_u64().unwrap() > 0, "{sys2}");
        assert!(sys2["threads"].as_u64().unwrap() > 0, "{sys2}");
        let src = sys2["memory_source"].as_str().unwrap();
        assert!(src == "cgroup" || src == "host", "unexpected source: {src}");
    }
}

#[test]
fn otlp_far_future_timestamps_are_clamped_and_pruned_by_retention() {
    let db = rizzdb::Database::in_memory().unwrap();
    let _ = seed_database(&db, Scale::Tiny).unwrap();
    ensure_extended_seed(&db).unwrap();
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let pg_addr = srv.local_addr();
    let db_url = format!(
        "postgres://rizzdb@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let assets_dir = tempfile::tempdir().unwrap();
    let app = Arc::new(PgShopApp::connect(PgConfig::parse_url(&db_url).unwrap(), None).unwrap());
    let web = PgDemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        Arc::clone(&app),
        assets_dir.path().to_path_buf(),
        Some(ADMIN_TOKEN.to_owned()),
    )
    .unwrap();
    let base = format!("http://{}", web.local_addr());
    let http = agent();

    let far_future = i64::MAX.to_string();

    // 1. Ingest year-2262 trace span, log record, and metric datapoint over public OTLP endpoints.
    let (st, v) = read_json(
        http.post(&format!("{base}/v1/traces"))
            .header("Content-Type", "application/json")
            .send(
                json!({
                    "resourceSpans": [{
                        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "ttl-probe" } }] },
                        "scopeSpans": [{
                            "spans": [{
                                "traceId": "22620000000000000000000000000001",
                                "spanId": "2262000000000001",
                                "name": "future-span",
                                "startTimeUnixNano": far_future,
                                "endTimeUnixNano": far_future
                            }]
                        }]
                    }]
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(st, 200, "trace ingest failed: {v}");
    assert_eq!(v["accepted"], 1);

    let (st, v) = read_json(
        http.post(&format!("{base}/v1/logs"))
            .header("Content-Type", "application/json")
            .send(
                json!({
                    "resourceLogs": [{
                        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "ttl-probe" } }] },
                        "scopeLogs": [{
                            "logRecords": [{
                                "timeUnixNano": far_future,
                                "severityText": "INFO",
                                "body": { "stringValue": "future-log-probe" }
                            }]
                        }]
                    }]
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(st, 200, "log ingest failed: {v}");
    assert_eq!(v["accepted"], 1);

    let (st, v) = read_json(
        http.post(&format!("{base}/v1/metrics"))
            .header("Content-Type", "application/json")
            .send(
                json!({
                    "resourceMetrics": [{
                        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "ttl-probe" } }] },
                        "scopeMetrics": [{
                            "metrics": [{
                                "name": "future.probe.metric",
                                "gauge": {
                                    "dataPoints": [{
                                        "timeUnixNano": far_future,
                                        "asDouble": 1.0
                                    }]
                                }
                            }]
                        }]
                    }]
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(st, 200, "metric ingest failed: {v}");
    assert_eq!(v["accepted"], 1);

    // 2. Verify stored timestamps are clamped near `now_unix_ns()` (within 6 minutes) and that
    //    retention with cutoff = now + 10 minutes deletes all three clamped rows.
    let pool =
        rizzdb_demo_shop::pg_pool::PgPool::connect(PgConfig::parse_url(&db_url).unwrap()).unwrap();
    let max_expected = now_unix_ns() + 6 * 60 * 1_000_000_000;
    let span_ts = pool
        .query(
            "SELECT start_ns FROM otel_spans WHERE trace_id = '22620000000000000000000000000001'",
        )
        .unwrap()
        .rows[0]
        .get_i64("start_ns")
        .unwrap();
    assert!(
        span_ts <= max_expected,
        "span start_ns was not clamped: {span_ts} > {max_expected}"
    );
    let log_ts = pool
        .query("SELECT timestamp_ns FROM otel_logs WHERE service = 'ttl-probe'")
        .unwrap()
        .rows[0]
        .get_i64("timestamp_ns")
        .unwrap();
    assert!(
        log_ts <= max_expected,
        "log timestamp_ns was not clamped: {log_ts} > {max_expected}"
    );
    let metric_ts = pool
        .query("SELECT timestamp_ns FROM otel_metrics WHERE name = 'future.probe.metric'")
        .unwrap()
        .rows[0]
        .get_i64("timestamp_ns")
        .unwrap();
    assert!(
        metric_ts <= max_expected,
        "metric timestamp_ns was not clamped: {metric_ts} > {max_expected}"
    );

    // Simulate retention sweeping 10 minutes ahead of now: all clamped records must be pruned.
    let cutoff = now_unix_ns() + 10 * 60 * 1_000_000_000;
    pool.query(&format!("DELETE FROM otel_spans WHERE start_ns < {cutoff}"))
        .unwrap();
    pool.query(&format!(
        "DELETE FROM otel_logs WHERE timestamp_ns < {cutoff}"
    ))
    .unwrap();
    pool.query(&format!(
        "DELETE FROM otel_metrics WHERE timestamp_ns < {cutoff}"
    ))
    .unwrap();

    assert_eq!(
        pool.query("SELECT COUNT(*) AS n FROM otel_spans WHERE trace_id = '22620000000000000000000000000001'")
            .unwrap()
            .rows[0]
            .get_i64("n")
            .unwrap(),
        0
    );
    assert_eq!(
        pool.query("SELECT COUNT(*) AS n FROM otel_logs WHERE service = 'ttl-probe'")
            .unwrap()
            .rows[0]
            .get_i64("n")
            .unwrap(),
        0
    );
    assert_eq!(
        pool.query("SELECT COUNT(*) AS n FROM otel_metrics WHERE name = 'future.probe.metric'")
            .unwrap()
            .rows[0]
            .get_i64("n")
            .unwrap(),
        0
    );
}
