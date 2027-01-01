//! Integration tests for `PgShopApp` admin routes (inventory, shipments, reviews, cart DELETE),
//! event tracking path validation, `/api/memory`, and `RIZZDB_ADMIN_TOKEN` write protection over
//! live `rizzdb-server` `pgwire`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;

use rizzdb_demo_shop::pg_pool::PgConfig;
use rizzdb_demo_shop::pg_shop::{PgDemoHttpServer, PgShopApp};
use rizzdb_demo_shop::seed::{Scale, ensure_extended_seed, seed_database};
use rizzdb_server::{Server, ServerConfig, ServerHandle};
use serde_json::json;

const TEST_ADMIN_TOKEN: &str = "demo-admin-secret-token";

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

fn spawn_pg_demo(
    admin_token: Option<String>,
) -> (ServerHandle, PgDemoHttpServer, String, tempfile::TempDir) {
    let assets_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(assets_dir.path().join("shop")).unwrap();
    std::fs::write(
        assets_dir.path().join("shop/app.js"),
        "window.__SHOP__=1;\n",
    )
    .unwrap();
    std::fs::write(
        assets_dir.path().join("shop/styles.css"),
        "body{margin:0}\n",
    )
    .unwrap();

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
    let url = format!(
        "postgres://rizzdb@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let cfg = PgConfig::parse_url(&url).unwrap();
    let app = Arc::new(PgShopApp::connect(cfg, None).unwrap());
    let web = PgDemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        app,
        assets_dir.path().to_path_buf(),
        admin_token,
    )
    .unwrap();
    let base = format!("http://{}", web.local_addr());
    (srv, web, base, assets_dir)
}

#[test]
fn pgwire_demo_inventory_shipments_reviews_cart_delete_and_security() {
    let (_srv, _web, base, _assets) = spawn_pg_demo(Some(TEST_ADMIN_TOKEN.to_owned()));
    let agent = http_agent();

    // 1. `/api/memory` reports pgwire mode and process metadata.
    let mut resp = agent.get(&format!("{base}/api/memory")).call().unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let mem: serde_json::Value =
        serde_json::from_str(&resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(mem["mode"], "pgwire");
    assert!(mem["instance"].as_str().is_some());

    // 2. Cart upsert + DELETE /api/cart/items/:id removes item cleanly.
    let r = agent
        .post(&format!("{base}/api/cart/items"))
        .header("Content-Type", "application/json")
        .send(json!({ "user_id": 7, "product_id": 1, "qty": 2 }).to_string())
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let mut r = agent
        .delete(&format!("{base}/api/cart/items/1?user_id=7"))
        .call()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let cart: serde_json::Value =
        serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
    assert!(cart["items"].as_array().unwrap().is_empty());

    // 3. Event tracking rejects unsafe page_path and accepts safe relative path.
    let bad_ev = agent
        .post(&format!("{base}/api/events/track"))
        .header("Content-Type", "application/json")
        .send(json!({ "event_type": "page_view", "page_path": "javascript:alert(1)" }).to_string())
        .unwrap();
    assert_eq!(bad_ev.status().as_u16(), 400);
    let bad_proto_rel = agent
        .post(&format!("{base}/api/events/track"))
        .header("Content-Type", "application/json")
        .send(json!({ "event_type": "page_view", "page_path": "//evil.example/x" }).to_string())
        .unwrap();
    assert_eq!(bad_proto_rel.status().as_u16(), 400);
    let ok_ev = agent
        .post(&format!("{base}/api/events/track"))
        .header("Content-Type", "application/json")
        .send(json!({ "event_type": "page_view", "page_path": "/c/laptops" }).to_string())
        .unwrap();
    assert_eq!(ok_ev.status().as_u16(), 200);

    // 4. Inventory read & token-guarded adjustment (403 without token, 409 on negative stock, 200 with token).
    let mut inv_resp = agent
        .get(&format!("{base}/api/inventory?limit=5"))
        .call()
        .unwrap();
    assert_eq!(inv_resp.status().as_u16(), 200);
    let inv: serde_json::Value =
        serde_json::from_str(&inv_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert!(!inv["warehouses"].as_array().unwrap().is_empty());
    let first_prod_id = inv["items"][0]["id"].as_i64().unwrap();
    let old_stock = inv["items"][0]["stock"].as_i64().unwrap();

    let unauth = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .send(json!({ "product_id": first_prod_id, "delta_qty": 5 }).to_string())
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 403);

    let wrong = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", "wrong-secret")
        .send(json!({ "product_id": first_prod_id, "delta_qty": 5 }).to_string())
        .unwrap();
    assert_eq!(wrong.status().as_u16(), 403);

    let neg = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "product_id": first_prod_id, "delta_qty": -(old_stock + 100) }).to_string())
        .unwrap();
    assert_eq!(neg.status().as_u16(), 409);

    let mut adj = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .send(
            json!({ "product_id": first_prod_id, "delta_qty": 7, "reason": "restock" }).to_string(),
        )
        .unwrap();
    assert_eq!(adj.status().as_u16(), 200);
    let adj_json: serde_json::Value =
        serde_json::from_str(&adj.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(adj_json["new_stock"].as_i64().unwrap(), old_stock + 7);

    // 5. Shipments listing and token-guarded status update.
    let mut sh_resp = agent
        .get(&format!("{base}/api/shipments?limit=5"))
        .call()
        .unwrap();
    assert_eq!(sh_resp.status().as_u16(), 200);
    let sh_json: serde_json::Value =
        serde_json::from_str(&sh_resp.body_mut().read_to_string().unwrap()).unwrap();
    if let Some(first_sh) = sh_json["shipments"].as_array().unwrap().first() {
        let sid = first_sh["id"].as_i64().unwrap();
        let unauth_sh = agent
            .post(&format!("{base}/api/shipments/{sid}/status"))
            .header("Content-Type", "application/json")
            .send(json!({ "status": "delivered" }).to_string())
            .unwrap();
        assert_eq!(unauth_sh.status().as_u16(), 403);

        let mut ok_sh = agent
            .post(&format!("{base}/api/shipments/{sid}/status"))
            .header("Content-Type", "application/json")
            .header("X-Admin-Token", TEST_ADMIN_TOKEN)
            .send(json!({ "status": "delivered", "note": "signed" }).to_string())
            .unwrap();
        assert_eq!(ok_sh.status().as_u16(), 200);
        let ok_sh_json: serde_json::Value =
            serde_json::from_str(&ok_sh.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(ok_sh_json["status"], "delivered");
    }

    // 6. Global reviews listing and token-guarded moderation.
    let mut rev_resp = agent
        .get(&format!("{base}/api/reviews?limit=5"))
        .call()
        .unwrap();
    assert_eq!(rev_resp.status().as_u16(), 200);
    let rev_json: serde_json::Value =
        serde_json::from_str(&rev_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert!(!rev_json["reviews"].as_array().unwrap().is_empty());
    let rid = rev_json["reviews"][0]["id"].as_i64().unwrap();
    let unauth_mod = agent
        .post(&format!("{base}/api/reviews/{rid}/moderate"))
        .header("Content-Type", "application/json")
        .send(json!({ "status": "hidden" }).to_string())
        .unwrap();
    assert_eq!(unauth_mod.status().as_u16(), 403);
    let ok_mod = agent
        .post(&format!("{base}/api/reviews/{rid}/moderate"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "status": "hidden" }).to_string())
        .unwrap();
    assert_eq!(ok_mod.status().as_u16(), 200);
}

#[test]
fn pgwire_demo_sql_explorer_lockdown_pool_hygiene_and_overflow_guards() {
    let assets_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(assets_dir.path().join("shop")).unwrap();

    let db = rizzdb::Database::in_memory().unwrap();
    let _ = seed_database(&db, Scale::Tiny).unwrap();
    ensure_extended_seed(&db).unwrap();
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(rizzdb_server::AuthConfig::scram_sha256(
                Some("rizz_rw".to_owned()),
                "rw-demo-secret",
            )),
            readonly_auth: Some(rizzdb_server::AuthConfig::scram_sha256(
                Some("rizz_ro".to_owned()),
                "ro-demo-secret",
            )),
            allow_maintenance: true,
            backup_root: Some(backup_dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let pg_addr = srv.local_addr();
    let rw_url = format!(
        "postgres://rizz_rw:rw-demo-secret@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let ro_url = format!(
        "postgres://rizz_ro:ro-demo-secret@{}:{}/rizzdb?sslmode=disable",
        pg_addr.ip(),
        pg_addr.port()
    );
    let mut rw_cfg = PgConfig::parse_url(&rw_url).unwrap();
    rw_cfg.pool_size = 2;
    let mut ro_cfg = PgConfig::parse_url(&ro_url).unwrap();
    ro_cfg.pool_size = 1; // force reuse of the exact same pooled read-only connection

    // Direct PgPool ReadyForQuery hygiene test: dropping a leased connection in `'T'` or `'E'`
    // rolls back cleanly so the next borrower always starts in `'I'`.
    {
        let hygiene_pool = rizzdb_demo_shop::pg_pool::PgPool::connect({
            let mut c = rw_cfg.clone();
            c.pool_size = 1;
            c
        })
        .unwrap();
        {
            let mut leased = hygiene_pool.get().unwrap();
            leased.query("BEGIN").unwrap();
            assert_eq!(leased.tx_state(), b'T');
            // Drop without COMMIT/ROLLBACK!
        }
        {
            let mut leased = hygiene_pool.get().unwrap();
            assert_eq!(leased.tx_state(), b'I');
            leased.query("BEGIN").unwrap();
            assert!(leased.query("SELECT 1 / 0").is_err());
            assert_eq!(leased.tx_state(), b'E');
            // Drop in aborted transaction state!
        }
        let res = hygiene_pool
            .query("SELECT COUNT(*) AS n FROM products")
            .unwrap();
        assert!(res.rows[0].get_i64("n").unwrap() > 0);
    }

    let app = Arc::new(PgShopApp::connect_with_readonly(rw_cfg, Some(ro_cfg), None).unwrap());
    let web = PgDemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        app,
        assets_dir.path().to_path_buf(),
        Some(TEST_ADMIN_TOKEN.to_owned()),
    )
    .unwrap();
    let base = format!("http://{}", web.local_addr());
    let agent = http_agent();

    let mut before_resp = agent.get(&format!("{base}/api/health")).call().unwrap();
    let before_health: serde_json::Value =
        serde_json::from_str(&before_resp.body_mut().read_to_string().unwrap()).unwrap();
    let orders_before = before_health["stats"]["orders"].as_i64().unwrap();
    let products_before = before_health["stats"]["products"].as_i64().unwrap();
    assert!(orders_before > 0 && products_before > 0);

    // 1. Every multi-statement, write, locking, GUC-poisoning, transaction-control, and maintenance
    //    payload to `POST /api/sql` must fail with 400 and leave database state and pooled
    //    connections uncorrupted.
    for hostile_sql in [
        "",
        "   ",
        "SELECT 1; DELETE FROM orders; DELETE FROM products",
        "select 1; update products set price_cents = 0",
        "WITH x AS (SELECT 1) SELECT * FROM x; DROP TABLE orders",
        "DELETE FROM orders RETURNING id",
        "UPDATE products SET price_cents = 1 RETURNING id",
        "INSERT INTO categories (id, slug, name) VALUES (999, 'x', 'x') RETURNING id",
        "EXPLAIN ANALYZE DELETE FROM orders",
        "SELECT * FROM products WHERE id = 1 FOR UPDATE",
        "SELECT * FROM products WHERE id = 1 FOR SHARE",
        "SET default_transaction_read_only = off",
        "SET transaction_read_only = off",
        "SET search_path = ''",
        "BEGIN",
        "BEGIN READ ONLY",
        "BEGIN READ WRITE",
        "CHECKPOINT",
        "VERIFY DATABASE",
        "BACKUP TO 'pwn'",
    ] {
        let resp = agent
            .post(&format!("{base}/api/sql"))
            .header("Content-Type", "application/json")
            .send(json!({ "sql": hostile_sql }).to_string())
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            400,
            "hostile /api/sql payload {hostile_sql:?} must be rejected with 400"
        );
    }

    // Read-only explorer still works immediately on the same 1-connection pool (`search_path` and
    // transaction state remained clean) and caps large result sets at 200 rows via `max_rows=201`.
    let mut ok_sql = agent
        .post(&format!("{base}/api/sql"))
        .header("Content-Type", "application/json")
        .send(json!({ "sql": "SELECT COUNT(*) AS n FROM orders" }).to_string())
        .unwrap();
    assert_eq!(ok_sql.status().as_u16(), 200);
    let ok_json: serde_json::Value =
        serde_json::from_str(&ok_sql.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(ok_json["row_count"], 1);
    assert_eq!(ok_json["truncated"], false);
    assert_eq!(
        ok_json["rows"][0][0]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .unwrap(),
        orders_before
    );

    let mut big_sql = agent
        .post(&format!("{base}/api/sql"))
        .header("Content-Type", "application/json")
        .send(json!({ "sql": "SELECT x FROM generate_series(1, 500) AS g(x)" }).to_string())
        .unwrap();
    assert_eq!(big_sql.status().as_u16(), 200);
    let big_json: serde_json::Value =
        serde_json::from_str(&big_sql.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(big_json["row_count"], 200);
    assert_eq!(big_json["rows"].as_array().unwrap().len(), 200);
    assert_eq!(big_json["truncated"], true);

    // Cumulative result-set byte cap (`4 MiB`) rejects wide-row amplification cleanly and keeps
    // the connection pool healthy.
    let wide_resp = agent
        .post(&format!("{base}/api/sql"))
        .header("Content-Type", "application/json")
        .send(
            json!({
                "sql": "SELECT repeat('x', 200000) FROM generate_series(1, 30)"
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(wide_resp.status().as_u16(), 400);
    let post_wide = agent
        .post(&format!("{base}/api/sql"))
        .header("Content-Type", "application/json")
        .send(json!({ "sql": "SELECT 42 AS answer" }).to_string())
        .unwrap();
    assert_eq!(post_wide.status().as_u16(), 200);

    // 2. Overflowing pagination and quantity parameters return 400 Bad Request without panicking.
    for bad_get in [
        "/api/products?page=18446744073709551615&limit=100",
        "/api/products?after=999999999&limit=50",
        "/api/products?limit=0",
        "/api/orders?page=18446744073709551615",
        "/api/customers?after=18446744073709551615",
        "/api/products/1/reviews?page=0",
    ] {
        let resp = agent.get(&format!("{base}{bad_get}")).call().unwrap();
        assert_eq!(
            resp.status().as_u16(),
            400,
            "overflowing GET {bad_get} must return 400"
        );
    }

    let bad_checkout = agent
        .post(&format!("{base}/api/checkout"))
        .header("Content-Type", "application/json")
        .send(
            json!({
                "user_id": 1,
                "items": [{ "product_id": 1, "qty": i64::MAX }]
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(bad_checkout.status().as_u16(), 400);

    let bad_cart = agent
        .post(&format!("{base}/api/cart/items"))
        .header("Content-Type", "application/json")
        .send(json!({ "user_id": 1, "product_id": 1, "qty": i64::MAX }).to_string())
        .unwrap();
    assert_eq!(bad_cart.status().as_u16(), 400);

    let bad_inv = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "product_id": 1, "delta_qty": i64::MAX }).to_string())
        .unwrap();
    assert_eq!(bad_inv.status().as_u16(), 400);

    let bad_patch = agent
        .patch(&format!("{base}/api/products/1"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "stock_delta": i64::MIN }).to_string())
        .unwrap();
    assert_eq!(bad_patch.status().as_u16(), 400);

    // Confirm storefront row counts remain completely untouched.
    let mut after_resp = agent.get(&format!("{base}/api/health")).call().unwrap();
    let after_health: serde_json::Value =
        serde_json::from_str(&after_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(
        after_health["stats"]["orders"].as_i64().unwrap(),
        orders_before
    );
    assert_eq!(
        after_health["stats"]["products"].as_i64().unwrap(),
        products_before
    );

    srv.shutdown().unwrap();
}

#[test]
fn pgwire_demo_cancel_order_auth_idempotence_concurrency_review_caps_and_security_headers() {
    let (_srv, _web, base, _assets) = spawn_pg_demo(Some(TEST_ADMIN_TOKEN.to_owned()));
    let agent = http_agent();

    // 1. Live HTTP responses include default security headers (200, 403, 400, static assets).
    for (url, expected_status) in [
        (format!("{base}/api/memory"), 200u16),
        (format!("{base}/app.js"), 200u16),
        (format!("{base}/api/products?limit=0"), 400u16),
    ] {
        let resp = agent.get(&url).call().unwrap();
        assert_eq!(resp.status().as_u16(), expected_status);
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            resp.headers()
                .get("referrer-policy")
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
    }

    // 2. Review creation enforces UTF-8 char caps on title (200) and body (4,096).
    let long_body = "r".repeat(4_097);
    let too_long_review = agent
        .post(&format!("{base}/api/products/1/reviews"))
        .header("Content-Type", "application/json")
        .send(json!({ "rating": 5, "title": "ok", "body": long_body }).to_string())
        .unwrap();
    assert_eq!(too_long_review.status().as_u16(), 400);

    let long_title = "t".repeat(201);
    let too_long_title = agent
        .post(&format!("{base}/api/products/1/reviews"))
        .header("Content-Type", "application/json")
        .send(json!({ "rating": 5, "title": long_title, "body": "valid body" }).to_string())
        .unwrap();
    assert_eq!(too_long_title.status().as_u16(), 400);

    let max_body = "r".repeat(4_096);
    let ok_review = agent
        .post(&format!("{base}/api/products/1/reviews"))
        .header("Content-Type", "application/json")
        .send(json!({ "rating": 5, "title": "boundary ok", "body": max_body }).to_string())
        .unwrap();
    assert_eq!(ok_review.status().as_u16(), 200);

    // Nonexistent product ID returns 404 Not Found rather than creating orphaned review rows.
    let missing_prod_review = agent
        .post(&format!("{base}/api/products/999999999/reviews"))
        .header("Content-Type", "application/json")
        .send(json!({ "rating": 5, "title": "orphan", "body": "missing product" }).to_string())
        .unwrap();
    assert_eq!(missing_prod_review.status().as_u16(), 404);

    // 3. Checkout a known product, then verify order cancel auth, idempotence, and transition guard.
    let get_stock = |pid: i64| -> i64 {
        let mut r = agent
            .get(&format!("{base}/api/products/{pid}"))
            .call()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        v["product"]["stock"].as_i64().unwrap()
    };

    // Ensure product 1 has plenty of stock for test orders.
    let restock = agent
        .post(&format!("{base}/api/inventory/adjust"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "product_id": 1, "delta_qty": 20, "reason": "test" }).to_string())
        .unwrap();
    assert_eq!(restock.status().as_u16(), 200);
    let stock_initial = get_stock(1);

    let mut order1_resp = agent
        .post(&format!("{base}/api/checkout"))
        .header("Content-Type", "application/json")
        .send(json!({ "user_id": 1, "items": [{ "product_id": 1, "qty": 3 }] }).to_string())
        .unwrap();
    assert_eq!(order1_resp.status().as_u16(), 200);
    let order1_json: serde_json::Value =
        serde_json::from_str(&order1_resp.body_mut().read_to_string().unwrap()).unwrap();
    let order1_id = order1_json["order_id"].as_i64().unwrap();
    assert_eq!(get_stock(1), stock_initial - 3);

    // Malformed repeated path segments and signed IDs are rejected with 400.
    for bad_cancel in [
        format!("{base}/api/orders/{order1_id}/cancel/cancel"),
        format!("{base}/api/orders/+{order1_id}/cancel"),
    ] {
        let resp = agent
            .post(&bad_cancel)
            .header("X-Admin-Token", TEST_ADMIN_TOKEN)
            .send_empty()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400, "expected 400 for {bad_cancel}");
    }

    // Unauthenticated cancel must return 403 and leave stock untouched.
    let unauth_cancel = agent
        .post(&format!("{base}/api/orders/{order1_id}/cancel"))
        .send_empty()
        .unwrap();
    assert_eq!(unauth_cancel.status().as_u16(), 403);
    assert_eq!(
        unauth_cancel
            .headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(get_stock(1), stock_initial - 3);

    // Valid paid -> packed transition succeeds and packed orders remain cancellable.
    let pack_ok = agent
        .post(&format!("{base}/api/orders/{order1_id}/transition"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "to_status": "packed" }).to_string())
        .unwrap();
    assert_eq!(pack_ok.status().as_u16(), 200);

    // Authorized first cancel restores +3 exactly once.
    let mut ok_cancel = agent
        .post(&format!("{base}/api/orders/{order1_id}/cancel"))
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send_empty()
        .unwrap();
    assert_eq!(ok_cancel.status().as_u16(), 200);
    let ok_cancel_json: serde_json::Value =
        serde_json::from_str(&ok_cancel.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(ok_cancel_json["stock_restored_units"].as_i64().unwrap(), 3);
    assert_eq!(get_stock(1), stock_initial);

    // Repeat cancel returns 409 Conflict with zero stock inflation.
    let repeat_cancel = agent
        .post(&format!("{base}/api/orders/{order1_id}/cancel"))
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send_empty()
        .unwrap();
    assert_eq!(repeat_cancel.status().as_u16(), 409);
    assert_eq!(get_stock(1), stock_initial);

    // Transitioning a cancelled order back to paid must fail with 409 Conflict.
    let revive = agent
        .post(&format!("{base}/api/orders/{order1_id}/transition"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "to_status": "paid" }).to_string())
        .unwrap();
    assert_eq!(revive.status().as_u16(), 409);

    // Forward-only lifecycle: shipped -> delivered -> returned succeeds, while regressing
    // shipped/delivered back to paid or cancelling them is rejected with 409 Conflict.
    let mut order3_resp = agent
        .post(&format!("{base}/api/checkout"))
        .header("Content-Type", "application/json")
        .send(json!({ "user_id": 1, "items": [{ "product_id": 1, "qty": 2 }] }).to_string())
        .unwrap();
    assert_eq!(order3_resp.status().as_u16(), 200);
    let order3_json: serde_json::Value =
        serde_json::from_str(&order3_resp.body_mut().read_to_string().unwrap()).unwrap();
    let order3_id = order3_json["order_id"].as_i64().unwrap();
    for next_status in ["packed", "shipped", "delivered"] {
        let r = agent
            .post(&format!("{base}/api/orders/{order3_id}/transition"))
            .header("Content-Type", "application/json")
            .header("X-Admin-Token", TEST_ADMIN_TOKEN)
            .send(json!({ "to_status": next_status }).to_string())
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "transition to {next_status}");
    }
    let regress = agent
        .post(&format!("{base}/api/orders/{order3_id}/transition"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "to_status": "paid" }).to_string())
        .unwrap();
    assert_eq!(regress.status().as_u16(), 409);
    let cancel_delivered = agent
        .post(&format!("{base}/api/orders/{order3_id}/cancel"))
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send_empty()
        .unwrap();
    assert_eq!(cancel_delivered.status().as_u16(), 409);
    let ret_ok = agent
        .post(&format!("{base}/api/orders/{order3_id}/transition"))
        .header("Content-Type", "application/json")
        .header("X-Admin-Token", TEST_ADMIN_TOKEN)
        .send(json!({ "to_status": "returned" }).to_string())
        .unwrap();
    assert_eq!(ret_ok.status().as_u16(), 200);
    let stock_after_order3 = get_stock(1);
    assert_eq!(stock_after_order3, stock_initial - 2);

    // 4. Concurrent cancel race: 6 threads race to cancel the same order; strictly one wins (200),
    //    all others get 409 Conflict, and stock returns to exact pre-checkout level.
    let mut order2_resp = agent
        .post(&format!("{base}/api/checkout"))
        .header("Content-Type", "application/json")
        .send(json!({ "user_id": 1, "items": [{ "product_id": 1, "qty": 4 }] }).to_string())
        .unwrap();
    assert_eq!(order2_resp.status().as_u16(), 200);
    let order2_json: serde_json::Value =
        serde_json::from_str(&order2_resp.body_mut().read_to_string().unwrap()).unwrap();
    let order2_id = order2_json["order_id"].as_i64().unwrap();
    assert_eq!(get_stock(1), stock_after_order3 - 4);

    let threads = 6usize;
    let barrier = Arc::new(std::sync::Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let b = Arc::clone(&barrier);
        let url = format!("{base}/api/orders/{order2_id}/cancel");
        handles.push(std::thread::spawn(move || {
            let cli = http_agent();
            b.wait();
            cli.post(&url)
                .header("X-Admin-Token", TEST_ADMIN_TOKEN)
                .send_empty()
                .unwrap()
                .status()
                .as_u16()
        }));
    }
    let statuses: Vec<u16> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_count = statuses.iter().filter(|&&s| s == 200).count();
    let conflict_count = statuses.iter().filter(|&&s| s == 409).count();
    assert_eq!(ok_count, 1, "expected exactly 1 winner, got {statuses:?}");
    assert_eq!(
        conflict_count,
        threads - 1,
        "expected all losers to return 409, got {statuses:?}"
    );
    assert_eq!(get_stock(1), stock_after_order3);
}
