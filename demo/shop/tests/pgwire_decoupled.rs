//! End-to-end integration test for the decoupled stateless `demo-shop` web backend talking to a
//! standalone `rizzdb-server` over PostgreSQL wire protocol (`pgwire`) with SCRAM-SHA-256 auth and
//! `/metrics` scraping.
//!
//! Covers every user-facing storefront, facet combination, product detail + reviews, cart,
//! checkout, orders, admin dashboard/customers, SQL explorer, and OTel TelemetryDock + `/monitoring`
//! endpoint so regressions cannot slip into the live Cloud Run demo.

use std::sync::Arc;

use rizzdb_demo_shop::pg_pool::PgConfig;
use rizzdb_demo_shop::pg_shop::{PgDemoHttpServer, PgShopApp, default_assets_dir};
use rizzdb_demo_shop::seed::{Scale, seed_database};
use rizzdb_server::{AuthConfig, Server, ServerConfig};

fn get_text(url: &str) -> String {
    ureq::get(url)
        .call()
        .unwrap_or_else(|e| panic!("GET {url} failed: {e}"))
        .body_mut()
        .read_to_string()
        .expect("GET response body should read as UTF-8")
}

fn get_json(url: &str) -> serde_json::Value {
    let text = get_text(url);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("GET {url} invalid JSON ({e}): {text}"))
}

fn post_json(url: &str, body: serde_json::Value) -> serde_json::Value {
    let text = ureq::post(url)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .unwrap_or_else(|e| panic!("POST {url} failed: {e}"))
        .body_mut()
        .read_to_string()
        .expect("POST response body should read as UTF-8");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("POST {url} invalid JSON ({e}): {text}"))
}

#[test]
fn decoupled_demo_shop_serves_storefront_checkout_analytics_and_otel_over_pgwire() {
    // 1. Seed a small demo dataset in memory (fast under parallel CI) and hand it to `rizzdb-server`.
    let db = rizzdb::Database::in_memory().unwrap();
    let _ = seed_database(&db, Scale::Small).unwrap();
    rizzdb_demo_shop::seed::ensure_extended_seed(&db).unwrap();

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

    // 4. Verify `/healthz`, `/readyz`, `/api/health`, `/api/categories`, and HTML entrypoints.
    let ready = get_json(&format!("{base}/readyz"));
    assert_eq!(ready["ready"], true);

    let health = get_json(&format!("{base}/api/health"));
    assert_eq!(health["mode"], "pgwire");
    assert!(health["stats"]["products"].as_i64().unwrap() > 0);

    let cats = get_json(&format!("{base}/api/categories"));
    assert_eq!(cats["categories"].as_array().unwrap().len(), 8);

    let home_html = get_text(&format!("{base}/"));
    assert!(home_html.contains("/app.js"));
    let mon_html = get_text(&format!("{base}/monitoring"));
    assert!(mon_html.contains("/otel.js") && mon_html.contains("/otel.css"));

    // 5. Verify catalog listing, URL-encoded multi-value facets, combined filters, and pagination.
    let prods = get_json(&format!("{base}/api/products?limit=5&in_stock=true"));
    let list = prods["products"].as_array().unwrap();
    assert_eq!(list.len(), 5);
    assert!(!prods["facets"]["brands"].as_array().unwrap().is_empty());
    assert!(!prods["facets"]["colors"].as_array().unwrap().is_empty());
    assert!(!prods["facets"]["warranties"].as_array().unwrap().is_empty());
    assert!(prods["facets"]["in_stock"]["true"].as_i64().unwrap() > 0);
    assert!(prods["facets"]["price"]["max_cents"].as_i64().unwrap() > 0);
    assert_eq!(prods["facets"]["ratings"].as_array().unwrap().len(), 3);
    let first_id = list[0]["id"].as_i64().unwrap();
    let initial_stock = list[0]["stock"].as_i64().unwrap();

    // URL-encoded multi-brand + multi-color + warranty + rating + in_stock combination.
    let multi = get_json(&format!(
        "{base}/api/products?brand=NordTech%2CAether&color=Obsidian+Black%2CSpace+Gray%2CSilver+Frost&warranty=12%2C24%2C36%2C60&in_stock=true&min_rating=35&limit=10"
    ));
    let multi_total = multi["total"].as_i64().unwrap();
    assert!(
        multi_total > 0,
        "combined URL-encoded facet filters must match products, got: {multi}"
    );
    for p in multi["products"].as_array().unwrap() {
        let b = p["brand"].as_str().unwrap();
        assert!(b == "NordTech" || b == "Aether", "unexpected brand {b}");
        assert!(p["in_stock"].as_bool().unwrap());
        assert!(p["rating_tenths"].as_i64().unwrap() >= 35);
    }

    // Category-specific JSON `specs` facets + cursor pagination (`after=2`).
    let cat1 = get_json(&format!("{base}/api/products?category=1&limit=5"));
    assert!(cat1["total"].as_i64().unwrap() > 5);
    let s1_facets = cat1["facets"]["text"]["s1"].as_array().unwrap();
    assert!(
        !s1_facets.is_empty(),
        "category 1 must expose s1 JSON facet"
    );
    let first_s1_val = s1_facets[0]["value"].as_str().unwrap();
    let cat1_filtered = get_json(&format!(
        "{base}/api/products?category=1&s1={}&limit=5",
        first_s1_val.replace(' ', "+")
    ));
    assert!(cat1_filtered["total"].as_i64().unwrap() > 0);
    let page2 = get_json(&format!("{base}/api/products?category=1&limit=5&after=2"));
    assert_ne!(
        cat1["products"][0]["id"].as_i64(),
        page2["products"][0]["id"].as_i64(),
        "cursor pagination must advance to page 2"
    );

    // Sorting: `price` (ASC), `-price` (DESC), and `-rating` (DESC).
    let by_price_asc = get_json(&format!("{base}/api/products?sort=price&limit=10"));
    let prices_asc: Vec<i64> = by_price_asc["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["price_cents"].as_i64().unwrap())
        .collect();
    assert!(
        prices_asc.windows(2).all(|w| w[0] <= w[1]),
        "sort=price must be ascending, got: {prices_asc:?}"
    );
    let by_price_desc = get_json(&format!("{base}/api/products?sort=-price&limit=10"));
    let prices_desc: Vec<i64> = by_price_desc["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["price_cents"].as_i64().unwrap())
        .collect();
    assert!(
        prices_desc.windows(2).all(|w| w[0] >= w[1]),
        "sort=-price must be descending, got: {prices_desc:?}"
    );
    assert!(
        prices_desc[0] > prices_asc[0],
        "highest price must exceed lowest price"
    );
    let by_rating_desc = get_json(&format!("{base}/api/products?sort=-rating&limit=10"));
    let ratings_desc: Vec<i64> = by_rating_desc["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["rating_tenths"].as_i64().unwrap())
        .collect();
    assert!(
        ratings_desc.windows(2).all(|w| w[0] >= w[1]),
        "sort=-rating must be descending, got: {ratings_desc:?}"
    );

    // 6. Verify typeahead FTS suggest matches `SuggestResponse`.
    let suggest = get_json(&format!("{base}/api/suggest?q=NordTech"));
    assert_eq!(suggest["query"], "NordTech");
    assert!(!suggest["brands"].as_array().unwrap().is_empty());
    assert!(suggest["products"].is_array());

    // 7. Verify product detail (`/api/products/:id`) with `specs` & `related`, plus GET/POST reviews.
    let detail = get_json(&format!("{base}/api/products/{first_id}?user_id=1"));
    assert_eq!(detail["product"]["id"].as_i64().unwrap(), first_id);
    assert!(
        !detail["product"]["specs"].as_array().unwrap().is_empty(),
        "product detail must include decoded specs"
    );
    assert!(
        !detail["related"].as_array().unwrap().is_empty(),
        "product detail must include related products"
    );

    let reviews_before = get_json(&format!("{base}/api/products/{first_id}/reviews?limit=20"));
    assert!(
        reviews_before["reviews"].is_array(),
        "reviews endpoint must return reviews array, got: {reviews_before}"
    );
    let count_before = reviews_before["count"].as_i64().unwrap();

    let created_review = post_json(
        &format!("{base}/api/products/{first_id}/reviews"),
        serde_json::json!({
            "user_id": 1,
            "rating": 5,
            "title": "Rock-solid pgwire test review",
            "body": "Verified end-to-end over PostgreSQL wire protocol."
        }),
    );
    assert!(created_review["new_rating_tenths"].as_i64().unwrap() >= 10);

    let reviews_after = get_json(&format!("{base}/api/products/{first_id}/reviews?limit=20"));
    assert_eq!(reviews_after["count"].as_i64().unwrap(), count_before + 1);

    // 8. Verify cart upsert + ACID checkout + orders list + order detail over `pgwire`.
    let cart = post_json(
        &format!("{base}/api/cart/items"),
        serde_json::json!({ "user_id": 1, "product_id": first_id, "qty": 1 }),
    );
    assert_eq!(cart["items"].as_array().unwrap().len(), 1);

    let checkout_resp = post_json(
        &format!("{base}/api/checkout"),
        serde_json::json!({
            "user_id": 1,
            "items": [{ "product_id": first_id, "qty": 1 }]
        }),
    );
    assert_eq!(checkout_resp["status"], "paid");
    let order_id = checkout_resp["order_id"].as_i64().unwrap();
    assert!(order_id > 0);

    let after_prod = get_json(&format!("{base}/api/products/{first_id}"));
    assert_eq!(
        after_prod["product"]["stock"].as_i64().unwrap(),
        initial_stock - 1
    );

    let orders = get_json(&format!("{base}/api/orders?user_id=1&limit=25"));
    assert!(
        orders["orders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"].as_i64() == Some(order_id)),
        "new order must appear in /api/orders"
    );

    let order_detail = get_json(&format!("{base}/api/orders/{order_id}"));
    assert_eq!(order_detail["order"]["id"].as_i64().unwrap(), order_id);
    assert_eq!(order_detail["items"].as_array().unwrap().len(), 1);

    // 9. Verify Admin dashboard, customers, and read-only SQL explorer.
    let dashboard = get_json(&format!("{base}/api/dashboard?window=7d"));
    assert!(dashboard["kpis"]["revenue_cents"].as_i64().unwrap() > 0);
    assert!(!dashboard["top_categories"].as_array().unwrap().is_empty());
    assert!(!dashboard["top_products"].as_array().unwrap().is_empty());

    let customers = get_json(&format!("{base}/api/customers?limit=10"));
    assert!(!customers["customers"].as_array().unwrap().is_empty());
    let cust1 = get_json(&format!("{base}/api/customers/1"));
    assert_eq!(cust1["customer"]["id"].as_i64().unwrap(), 1);

    let sql_res = post_json(
        &format!("{base}/api/sql"),
        serde_json::json!({ "sql": "SELECT COUNT(*) AS n FROM orders" }),
    );
    assert_eq!(sql_res["row_count"], 1);

    // 10. Verify TelemetryDock + `/monitoring` OTel endpoints (overview, traces, trace detail, logs).
    let overview = get_json(&format!("{base}/api/otel/overview?window_secs=900"));
    assert_eq!(overview["mode"], "pgwire");
    assert_eq!(overview["server_metrics_reachable"], true);
    assert!(overview["kpis"]["total_requests"].as_u64().unwrap() >= 10);
    assert!(overview["kpis"]["db_spans"].as_u64().unwrap() >= 10);
    assert!(overview["kpis"]["total_logs"].as_u64().unwrap() >= 10);
    assert_eq!(overview["engine"]["status"], "healthy");
    assert!(!overview["routes"].as_array().unwrap().is_empty());
    assert!(!overview["buckets"].as_array().unwrap().is_empty());

    let traces = get_json(&format!("{base}/api/otel/traces?window_secs=900&limit=18"));
    let trace_list = traces["traces"].as_array().unwrap();
    assert!(!trace_list.is_empty(), "traces list must be populated");
    let sample_tid = trace_list[0]["trace_id"].as_str().unwrap();
    let trace_detail = get_json(&format!("{base}/api/otel/traces/{sample_tid}"));
    assert!(
        !trace_detail["spans"].as_array().unwrap().is_empty(),
        "trace detail must return root + DB spans"
    );

    let logs = get_json(&format!("{base}/api/otel/logs?window_secs=900&limit=25"));
    let log_list = logs["logs"].as_array().unwrap();
    assert!(!log_list.is_empty(), "logs list must be populated");
    assert!(log_list[0]["body"].as_str().unwrap().contains("pgwire SQL"));

    drop(web);
    srv.shutdown().unwrap();
}

fn get_status_and_json(url: &str) -> (u16, serde_json::Value) {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut resp = agent
        .get(url)
        .call()
        .unwrap_or_else(|e| panic!("GET {url} transport error: {e}"));
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .expect("GET response body should read as UTF-8");
    let json = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("GET {url} invalid JSON ({e}): {text}"));
    (status, json)
}

#[test]
#[allow(clippy::disallowed_methods)] // concurrent real-HTTP client threads outside simulation
fn lazy_demo_shop_starts_before_db_and_recovers_across_server_restart() {
    // 1. Seed a persistent demo database on disk so data survives a full `rizzdb-server` restart.
    let dir = tempfile::tempdir().unwrap();
    {
        let db = rizzdb_demo_shop::seed::open_or_create(dir.path()).unwrap();
        let _ = seed_database(&db, Scale::Small).unwrap();
        rizzdb_demo_shop::seed::ensure_extended_seed(&db).unwrap();
        db.close().unwrap();
    }

    // Pick a free port outside the OS ephemeral port ranges (Linux 32768..60999, macOS/BSD
    // 49152..65535) so parallel tests calling `TcpListener::bind("127.0.0.1:0")` cannot steal it
    // while `rizzdb-server` is stopped during the lazy-boot and rollout-restart windows.
    let pg_addr = {
        let base_port = 18_000u16 + ((std::process::id() as u16).wrapping_mul(37) % 10_000);
        let mut chosen = None;
        for offset in 0..2_000u16 {
            let port = 18_000u16 + ((base_port - 18_000u16 + offset) % 12_000);
            if let Ok(probe) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                chosen = Some(probe.local_addr().unwrap());
                break;
            }
        }
        chosen.unwrap_or_else(|| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
        })
    };
    let url = format!(
        "postgres://shop_user:shop-secret-pw@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let cfg = PgConfig::parse_url(&url).unwrap();

    // 2. Bind `demo-shop` immediately via `new_lazy` while `rizzdb-server` is still down.
    let app = Arc::new(PgShopApp::new_lazy(cfg, None));
    let web = PgDemoHttpServer::bind_with_assets("127.0.0.1:0", app, default_assets_dir()).unwrap();
    let base = format!("http://{}", web.local_addr());

    let (healthz_status, healthz) = get_status_and_json(&format!("{base}/healthz"));
    assert_eq!(healthz_status, 200);
    assert_eq!(healthz["ok"], true);

    let (readyz_status, readyz) = get_status_and_json(&format!("{base}/readyz"));
    assert_eq!(
        readyz_status, 503,
        "readyz must be 503 while DB is down: {readyz}"
    );
    assert_eq!(readyz["ready"], false);

    let (api_health_status, api_health) = get_status_and_json(&format!("{base}/api/health"));
    assert_eq!(
        api_health_status, 503,
        "/api/health must return 503 (never fake ok:true) while DB is down: {api_health}"
    );
    assert_eq!(api_health["ok"], false);

    // 3. Start `rizzdb-server` on the configured port; verify lazy readiness & watermark init.
    let start_server = || {
        for attempt in 0..40 {
            let db = rizzdb::Database::open(dir.path()).unwrap();
            match Server::start(
                db,
                ServerConfig {
                    listen_addr: pg_addr.to_string(),
                    auth: Some(AuthConfig::scram_sha256(
                        Some("shop_user".to_owned()),
                        "shop-secret-pw",
                    )),
                    ..Default::default()
                },
            ) {
                Ok(srv) => return srv,
                Err(e)
                    if attempt + 1 < 40
                        && e.to_string()
                            .to_ascii_lowercase()
                            .contains("address already in use") =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(e) => panic!("Server::start({pg_addr}) failed: {e}"),
            }
        }
        unreachable!()
    };
    let srv1 = start_server();

    let (readyz_status, readyz) = get_status_and_json(&format!("{base}/readyz"));
    assert_eq!(
        readyz_status, 200,
        "readyz should recover once DB starts: {readyz}"
    );
    assert_eq!(readyz["ready"], true);

    let (api_health_status, api_health) = get_status_and_json(&format!("{base}/api/health"));
    assert_eq!(api_health_status, 200);
    assert_eq!(api_health["ok"], true);
    let initial_orders = api_health["stats"]["orders"].as_i64().unwrap();
    assert!(initial_orders > 0, "seeded orders must be visible");

    // Populate multiple pooled connections concurrently so the pool holds >1 idle socket.
    let b1 = format!("{base}/api/categories");
    let b2 = format!("{base}/api/products?limit=2");
    let h1 = std::thread::spawn(move || get_json(&b1));
    let h2 = std::thread::spawn(move || get_json(&b2));
    let _ = h1.join().unwrap();
    let prods = h2.join().unwrap();
    let first_id = prods["products"][0]["id"].as_i64().unwrap();

    // First write verifies lazy watermarks picked up `MAX(id) + 1` (no PK collision).
    let order1 = post_json(
        &format!("{base}/api/checkout"),
        serde_json::json!({
            "user_id": 1,
            "items": [{ "product_id": first_id, "qty": 1 }]
        }),
    );
    assert_eq!(order1["status"], "paid");
    let order_id_1 = order1["order_id"].as_i64().unwrap();
    assert!(order_id_1 > initial_orders);

    // 4. Shut down `rizzdb-server` (simulating a DB container rollout) and verify 503 probes.
    srv1.shutdown().unwrap();

    let (healthz_status, _) = get_status_and_json(&format!("{base}/healthz"));
    assert_eq!(healthz_status, 200);
    let (readyz_status, readyz) = get_status_and_json(&format!("{base}/readyz"));
    assert_eq!(
        readyz_status, 503,
        "readyz must report 503 during DB restart: {readyz}"
    );
    assert_eq!(readyz["ready"], false);
    let (api_health_status, api_health) = get_status_and_json(&format!("{base}/api/health"));
    assert_eq!(
        api_health_status, 503,
        "/api/health must report 503 during DB restart: {api_health}"
    );
    assert_eq!(api_health["ok"], false);

    // 5. Restart `rizzdb-server` on the same port; stale idle sockets must be discarded and
    //    subsequent probes + transactional checkout must succeed cleanly.
    let srv2 = start_server();

    let (readyz_status, readyz) = get_status_and_json(&format!("{base}/readyz"));
    assert_eq!(
        readyz_status, 200,
        "readyz must recover after DB restart: {readyz}"
    );
    assert_eq!(readyz["ready"], true);

    let (api_health_status, api_health) = get_status_and_json(&format!("{base}/api/health"));
    assert_eq!(api_health_status, 200);
    assert_eq!(
        api_health["stats"]["orders"].as_i64().unwrap(),
        initial_orders + 1
    );

    let order2 = post_json(
        &format!("{base}/api/checkout"),
        serde_json::json!({
            "user_id": 1,
            "items": [{ "product_id": first_id, "qty": 1 }]
        }),
    );
    assert_eq!(order2["status"], "paid");
    let order_id_2 = order2["order_id"].as_i64().unwrap();
    assert!(order_id_2 > order_id_1);

    drop(web);
    srv2.shutdown().unwrap();
}
