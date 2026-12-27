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
