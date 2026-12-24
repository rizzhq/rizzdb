//! End-to-end integration test for the decoupled stateless `demo-shop` web backend talking to a
//! standalone `rizzdb-server` over PostgreSQL wire protocol (`pgwire`) with SCRAM-SHA-256 auth and
//! `/metrics` scraping.

use std::sync::Arc;

use rizzdb_demo_shop::http::default_assets_dir;
use rizzdb_demo_shop::pg_pool::PgConfig;
use rizzdb_demo_shop::pg_shop::{PgDemoHttpServer, PgShopApp};
use rizzdb_demo_shop::seed::{Scale, seed_database};
use rizzdb_server::{AuthConfig, Server, ServerConfig};

fn get_json(url: &str) -> serde_json::Value {
    let text = ureq::get(url)
        .call()
        .expect("GET request should succeed")
        .body_mut()
        .read_to_string()
        .expect("GET response body should read as UTF-8");
    serde_json::from_str(&text).expect("GET response body should be valid JSON")
}

fn post_json(url: &str, body: serde_json::Value) -> serde_json::Value {
    let text = ureq::post(url)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .expect("POST request should succeed")
        .body_mut()
        .read_to_string()
        .expect("POST response body should read as UTF-8");
    serde_json::from_str(&text).expect("POST response body should be valid JSON")
}

#[test]
fn decoupled_demo_shop_serves_storefront_checkout_analytics_and_otel_over_pgwire() {
    // 1. Seed a small demo dataset in memory (fast under parallel CI) and hand it to `rizzdb-server`.
    let db = rizzdb::Database::in_memory().unwrap();
    let events = Arc::new(rizzdb_events::EventStore::open(db.engine_arc(), "events").unwrap());
    let _ = seed_database(&db, &events, Scale::Small).unwrap();
    rizzdb_demo_shop::seed::ensure_extended_seed(&db).unwrap();
    drop(events);

    // 2. Start standalone `rizzdb-server` with SCRAM-SHA-256 auth and HTTP `/metrics`.
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            auth: Some(AuthConfig::scram_sha256(
                Some("shop_user".to_owned()),
                "shop-secret-pw",
            )),
            ..Default::default()
        },
    )
    .unwrap();
    let pg_addr = srv.local_addr();
    let metrics_url = format!("http://{}/metrics", srv.metrics_addr().unwrap());

    // 3. Start stateless `PgDemoHttpServer` connected strictly via `DATABASE_URL` over `pgwire`.
    let url = format!(
        "postgres://shop_user:shop-secret-pw@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let cfg = PgConfig::parse_url(&url).unwrap();
    let app = Arc::new(PgShopApp::connect(cfg, Some(metrics_url)).unwrap());
    let web = PgDemoHttpServer::bind_with_assets("127.0.0.1:0", app, default_assets_dir()).unwrap();
    let base = format!("http://{}", web.local_addr());

    // 4. Verify `/healthz`, `/readyz`, `/api/health`, `/api/categories`.
    let ready = get_json(&format!("{base}/readyz"));
    assert_eq!(ready["ready"], true);

    let health = get_json(&format!("{base}/api/health"));
    assert_eq!(health["mode"], "pgwire");
    assert!(health["stats"]["products"].as_i64().unwrap() > 0);

    let cats = get_json(&format!("{base}/api/categories"));
    assert!(!cats["categories"].as_array().unwrap().is_empty());

    // 5. Verify catalog listing + disjunctive brand facets + typeahead FTS search.
    let prods = get_json(&format!("{base}/api/products?limit=5&in_stock=true"));
    let list = prods["products"].as_array().unwrap();
    assert_eq!(list.len(), 5);
    assert!(!prods["facets"]["brands"].as_array().unwrap().is_empty());
    let first_id = list[0]["id"].as_i64().unwrap();
    let initial_stock = list[0]["stock"].as_i64().unwrap();

    let suggest = get_json(&format!("{base}/api/suggest?q=pro"));
    assert!(suggest["suggestions"].is_array());

    // 6. Verify ACID hot-SKU checkout decrements stock and creates an order over `pgwire`.
    let checkout_resp = post_json(
        &format!("{base}/api/checkout"),
        serde_json::json!({
            "user_id": 1,
            "items": [{ "product_id": first_id, "qty": 1 }]
        }),
    );
    assert_eq!(checkout_resp["status"], "paid");
    assert!(checkout_resp["order_id"].as_i64().unwrap() > 0);

    let after_prod = get_json(&format!("{base}/api/products/{first_id}"));
    assert_eq!(
        after_prod["product"]["stock"].as_i64().unwrap(),
        initial_stock - 1
    );

    // 7. Verify HTAP analytics, read-only SQL explorer, and OTel summary + `/metrics` scrape.
    let analytics = get_json(&format!("{base}/api/analytics"));
    assert!(!analytics["by_status"].as_array().unwrap().is_empty());

    let sql_res = post_json(
        &format!("{base}/api/sql"),
        serde_json::json!({ "sql": "SELECT COUNT(*) AS n FROM orders" }),
    );
    assert_eq!(sql_res["row_count"], 1);

    let otel = get_json(&format!("{base}/api/otel/summary"));
    assert_eq!(otel["mode"], "pgwire");
    assert_eq!(otel["server_metrics_reachable"], true);
    assert!(otel["spans_recorded"].as_u64().unwrap() >= 5);

    drop(web);
    srv.shutdown().unwrap();
}
