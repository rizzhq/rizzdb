//! End-to-end dogfooding test: demo e-shop requests automatically populate embedded OTel traces,
//! logs, and metrics queryable via `/api/otel/*` and rendered by `/monitoring`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rizzdb_demo_shop::http::DemoHttpServer;
use rizzdb_demo_shop::seed::{Scale, open_or_create, seed_database};
use rizzdb_demo_shop::shop::ShopApp;
use serde_json::Value;

fn get_json(url: &str) -> Value {
    let mut resp = ureq::get(url).call().expect("GET ok");
    assert_eq!(resp.status(), 200);
    let body = resp.body_mut().read_to_string().expect("read body");
    serde_json::from_str(&body).expect("json")
}

#[test]
// Wall-clock wait deadline for async HTTP/OTLP flush sits outside deterministic simulation (ADR-0011).
#[allow(clippy::disallowed_methods)]
fn demo_shop_dogfoods_embedded_otel_traces_logs_metrics_and_monitoring_ui() {
    let dir = tempfile::tempdir().expect("tempdir");
    let assets_dir = tempfile::tempdir().expect("assets tempdir");
    std::fs::create_dir_all(assets_dir.path().join("otel")).expect("mkdir otel");
    std::fs::write(
        assets_dir.path().join("otel/styles.css"),
        ".otel-shell { display: block; }\n",
    )
    .expect("write otel css");
    std::fs::write(
        assets_dir.path().join("otel/app.js"),
        "window.__RIZZ_OTEL__ = true;\n",
    )
    .expect("write otel js");

    let (db, events) = open_or_create(dir.path()).expect("open_or_create");
    seed_database(&db, &events, Scale::Small).expect("seed small");
    let otel_cfg = rizzdb_otel::OtelConfig {
        data_dir: Some(dir.path().to_path_buf()),
        open_ms: Some(55.2),
        ..rizzdb_otel::OtelConfig::default()
    };
    let app = Arc::new(ShopApp::new_with_otel_config(db, events, otel_cfg).expect("ShopApp::new"));
    let srv = DemoHttpServer::bind_with_assets(
        "127.0.0.1:0",
        Arc::clone(&app),
        assets_dir.path().to_path_buf(),
    )
    .expect("bind");
    let base = format!("http://{}", srv.local_addr());

    // 1. Exercise real demo-shop endpoints.
    let _ = get_json(&format!("{base}/api/products?category=1&limit=10"));
    let _ = get_json(&format!("{base}/api/products/1?user_id=7"));
    let _ = get_json(&format!("{base}/api/analytics"));

    // 2. Wait briefly for the async LocalTelemetrySink background batch to flush into OtelStore.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut overview = Value::Null;
    while Instant::now() < deadline {
        overview = get_json(&format!("{base}/api/otel/overview?window_secs=3600"));
        if overview["kpis"]["total_requests"].as_u64().unwrap_or(0) >= 3
            && overview["kpis"]["total_logs"].as_u64().unwrap_or(0) >= 3
            && overview["kpis"]["total_metrics"].as_u64().unwrap_or(0) >= 3
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(
        overview["kpis"]["total_requests"].as_u64().unwrap_or(0) >= 3,
        "expected >=3 traced shop requests, got: {overview}"
    );
    assert!(
        overview["kpis"]["db_spans"].as_u64().unwrap_or(0) >= 3,
        "expected RizzDB child spans from shop queries, got: {overview}"
    );
    assert!(
        overview["kpis"]["total_logs"].as_u64().unwrap_or(0) >= 3,
        "expected >=3 correlated request logs, got: {overview}"
    );
    assert!(
        overview["kpis"]["total_metrics"].as_u64().unwrap_or(0) >= 3,
        "expected >=3 ingested metric points, got: {overview}"
    );
    assert!(
        matches!(
            overview["engine"]["status"].as_str(),
            Some("healthy" | "warning" | "degraded")
        ),
        "expected engine health status, got: {}",
        overview["engine"]
    );
    assert!(
        overview["engine"]["cache_capacity_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "expected positive block cache capacity: {}",
        overview["engine"]
    );
    assert!(
        overview["engine"]["query_memory_limit_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "expected configured query memory limit: {}",
        overview["engine"]
    );
    assert!(
        overview["system"]["db_total_bytes"].as_u64().unwrap_or(0) > 0,
        "expected positive db_total_bytes: {}",
        overview["system"]
    );
    assert_eq!(overview["system"]["open_ms"].as_f64(), Some(55.2));
    assert!(
        !overview["system"]["history"]
            .as_array()
            .expect("history array")
            .is_empty()
    );

    // 3. Verify Trace Explorer returns traces with RizzDB child spans + correlated logs.
    let traces = get_json(&format!("{base}/api/otel/traces?window_secs=3600"));
    let list = traces["traces"].as_array().expect("traces array");
    assert!(list.len() >= 3);
    let tid = list[0]["trace_id"].as_str().expect("trace_id");
    let wf = get_json(&format!("{base}/api/otel/traces/{tid}"));
    assert!(wf["spans"].as_array().expect("spans").len() >= 2);
    assert!(!wf["logs"].as_array().expect("logs").is_empty());

    // 4. Verify Metrics Explorer exposes both HTTP and RizzDB engine metrics.
    let metrics = get_json(&format!("{base}/api/otel/metrics?window_secs=3600"));
    let names: Vec<&str> = metrics["metrics"]
        .as_array()
        .expect("metrics array")
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert!(
        names.contains(&"http.server.duration"),
        "metrics: {names:?}"
    );
    assert!(
        names.contains(&"rizzdb.wal.retained_bytes"),
        "metrics: {names:?}"
    );
    assert!(
        names.contains(&"rizzdb.query_memory.used_bytes"),
        "metrics: {names:?}"
    );
    assert!(names.contains(&"rizzdb.lsm.stalls"), "metrics: {names:?}");

    // 5. Verify Monitoring UI HTML & runtime-served assets load directly under /monitoring.
    let ui_html = ureq::get(&format!("{base}/monitoring"))
        .call()
        .expect("GET /monitoring")
        .body_mut()
        .read_to_string()
        .expect("read html");
    assert!(ui_html.contains("RizzDB Observability"));
    let otel_css = ureq::get(&format!("{base}/otel.css"))
        .call()
        .expect("GET /otel.css")
        .body_mut()
        .read_to_string()
        .expect("read css");
    assert!(otel_css.contains(".otel-shell"));
    let otel_js = ureq::get(&format!("{base}/otel.js"))
        .call()
        .expect("GET /otel.js")
        .body_mut()
        .read_to_string()
        .expect("read js");
    assert!(otel_js.contains("__RIZZ_OTEL__"));

    srv.shutdown();
}
