//! End-to-end integration tests for the complete e-shop operational workflows and
//! administration console (cart persistence, hot-SKU checkout contention, full order
//! lifecycle with stock release, warehouse inventory adjustments, shipment tracking sync,
//! user role/status management, product reviews + moderation, and zero-ETL admin HTAP).
#![allow(clippy::unwrap_used)]
#![allow(clippy::disallowed_methods)] // OS client threads racing HTTP requests against live server (ADR-0011)

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;

use rizzdb_demo_shop::http::DemoHttpServer;
use rizzdb_demo_shop::seed::{Scale, seed_database};
use rizzdb_demo_shop::shop::ShopApp;
use serde_json::json;

thread_local! {
    static KEEP_ALIVE: std::cell::RefCell<Option<(std::net::SocketAddr, BufReader<TcpStream>, TcpStream)>> =
        const { std::cell::RefCell::new(None) };
}

const TEST_ADMIN_TOKEN: &str = "test-admin-secret";

fn bind_admin_test_server(app: Arc<ShopApp>) -> DemoHttpServer {
    DemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        app,
        rizzdb_demo_shop::http::default_assets_dir(),
        Some(TEST_ADMIN_TOKEN.to_owned()),
    )
    .unwrap()
}

fn send_http(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    method: &str,
    path: &str,
    body_str: &str,
    extra_header: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let extra = extra_header.map_or_else(String::new, |h| format!("{h}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{body_str}",
        body_str.len()
    );
    writer.write_all(req.as_bytes())?;
    writer.flush()?;

    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "closed keep-alive socket",
        ));
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr)?;
        let t = hdr.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap();
        }
    }
    let mut buf = vec![0u8; content_len];
    reader.read_exact(&mut buf)?;
    Ok((status, String::from_utf8(buf).unwrap()))
}

fn http_json_with_header(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
    extra_header: Option<&str>,
) -> (u16, serde_json::Value) {
    let body_str = body.map(ToString::to_string).unwrap_or_default();
    let (status, text) = KEEP_ALIVE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some((cached_addr, reader, writer)) = guard.as_mut()
            && *cached_addr == addr
            && let Ok(res) = send_http(reader, writer, method, path, &body_str, extra_header)
        {
            return res;
        }
        *guard = None;
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let res = send_http(
            &mut reader,
            &mut writer,
            method,
            path,
            &body_str,
            extra_header,
        )
        .unwrap();
        *guard = Some((addr, reader, writer));
        res
    });
    (status, serde_json::from_str(&text).unwrap())
}

fn http_json(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> (u16, serde_json::Value) {
    http_json_with_header(
        addr,
        method,
        path,
        body,
        Some("X-Admin-Token: test-admin-secret"),
    )
}

#[test]
fn admin_full_eshop_lifecycle_and_hot_sku_contention() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();

    // 0. Legacy /api/admin/* namespace is completely removed (404).
    let (st_legacy, _) = http_json(addr, "GET", "/api/admin/dashboard", None);
    assert_eq!(
        st_legacy, 404,
        "legacy /api/admin/dashboard must return 404"
    );
    let (st_legacy2, _) = http_json(addr, "GET", "/api/admin/products", None);
    assert_eq!(
        st_legacy2, 404,
        "legacy /api/admin/products must return 404"
    );

    // 1. Analytics overview (zero-ETL live HTAP dashboard).
    let (st, ov) = http_json(addr, "GET", "/api/analytics/overview", None);
    assert_eq!(st, 200, "{ov}");
    assert_eq!(ov["kpis"]["total_orders"], 100);
    assert_eq!(ov["kpis"]["total_users"], 60);
    assert_eq!(ov["warehouses"].as_array().unwrap().len(), 3);
    assert!(!ov["carriers"].as_array().unwrap().is_empty());

    // 2. Inventory adjustment, product management view, & negative-stock guard.
    let (st, prod1) = http_json(addr, "GET", "/api/products/1?user_id=42", None);
    assert_eq!(st, 200);
    let init_stock = prod1["product"]["stock"].as_i64().unwrap();
    let (st, prod1_mgmt) = http_json(addr, "GET", "/api/products/1?view=manage", None);
    assert_eq!(st, 200, "{prod1_mgmt}");
    assert_eq!(prod1_mgmt["product"]["id"], 1);
    let (st, adj) = http_json(
        addr,
        "POST",
        "/api/inventory/adjust",
        Some(&json!({
            "product_id": 1,
            "warehouse_id": 1,
            "delta_qty": 15,
            "reason": "supplier_restock"
        })),
    );
    assert_eq!(st, 200, "{adj}");
    assert_eq!(adj["new_stock"], init_stock + 15);

    let (st, neg_err) = http_json(
        addr,
        "POST",
        "/api/inventory/adjust",
        Some(&json!({
            "product_id": 1,
            "warehouse_id": 1,
            "delta_qty": -(init_stock + 999),
            "reason": "bad_adjustment"
        })),
    );
    assert_eq!(st, 409, "{neg_err}");

    // 3. Persistent cart -> checkout -> full order lifecycle (paid -> packed -> shipped -> delivered -> returned).
    let (st, cart) = http_json(
        addr,
        "POST",
        "/api/cart/items",
        Some(&json!({"user_id": 42, "product_id": 1, "qty": 3})),
    );
    assert_eq!(st, 200, "{cart}");
    assert_eq!(cart["items"].as_array().unwrap().len(), 1);
    assert_eq!(cart["items"][0]["qty"], 3);

    let (st, co) = http_json(
        addr,
        "POST",
        "/api/checkout",
        Some(&json!({"user_id": 42, "items": [{"product_id": 1, "qty": 3}]})),
    );
    assert_eq!(st, 200, "{co}");
    let order_id = co["order_id"].as_i64().unwrap();

    // Checkout cleared persisted cart and decremented stock.
    let (st, cart_after) = http_json(addr, "GET", "/api/cart?user_id=42", None);
    assert_eq!(st, 200);
    assert!(cart_after["items"].as_array().unwrap().is_empty());

    let (st, prod_after_co) = http_json(addr, "GET", "/api/products/1?user_id=42", None);
    assert_eq!(st, 200);
    assert_eq!(prod_after_co["product"]["stock"], init_stock + 12);

    // Transition paid -> packed -> shipped (creates shipment) -> shipment delivered syncs order!
    let (st, tr1) = http_json(
        addr,
        "POST",
        &format!("/api/orders/{order_id}/transition"),
        Some(&json!({
            "to_status": "packed",
            "actor": "staff:4",
            "warehouse_id": 1,
            "carrier": "DHL Express",
            "note": "Packed at Prague hub"
        })),
    );
    assert_eq!(st, 200, "{tr1}");
    let shipment_id = tr1["shipment_id"].as_i64().unwrap();

    let (st, sh_upd) = http_json(
        addr,
        "POST",
        &format!("/api/shipments/{shipment_id}/status"),
        Some(
            &json!({"status": "delivered", "actor": "dhl-webhook", "note": "Signed at front desk"}),
        ),
    );
    assert_eq!(st, 200, "{sh_upd}");
    assert_eq!(sh_upd["order_status"], "delivered");

    // Full order detail shows line items, shipment, and audit trail.
    let (st, det) = http_json(addr, "GET", &format!("/api/orders/{order_id}"), None);
    assert_eq!(st, 200, "{det}");
    assert_eq!(det["order"]["status"], "delivered");
    assert_eq!(det["shipment"]["status"], "delivered");
    assert!(det["events"].as_array().unwrap().len() >= 3);

    // Return restores stock atomically!
    let (st, ret) = http_json(
        addr,
        "POST",
        &format!("/api/orders/{order_id}/transition"),
        Some(&json!({"to_status": "returned", "actor": "admin:1", "note": "Customer RMA"})),
    );
    assert_eq!(st, 200, "{ret}");
    assert_eq!(ret["stock_restored_units"], 3);
    let (st, prod_after_ret) = http_json(addr, "GET", "/api/products/1?user_id=42", None);
    assert_eq!(st, 200);
    assert_eq!(prod_after_ret["product"]["stock"], init_stock + 15);

    // 4. Customer self-cancellation also restores stock atomically.
    let (st, co2) = http_json(
        addr,
        "POST",
        "/api/checkout",
        Some(&json!({"user_id": 42, "items": [{"product_id": 1, "qty": 2}]})),
    );
    assert_eq!(st, 200);
    let order2_id = co2["order_id"].as_i64().unwrap();
    let (st, canc) = http_json(
        addr,
        "POST",
        &format!("/api/orders/{order2_id}/cancel"),
        Some(&json!({"user_id": 42})),
    );
    assert_eq!(st, 200, "{canc}");
    assert_eq!(canc["stock_restored_units"], 2);
    let (st, prod_after_canc) = http_json(addr, "GET", "/api/products/1?user_id=42", None);
    assert_eq!(st, 200);
    assert_eq!(prod_after_canc["product"]["stock"], init_stock + 15);

    // 5. Reviews: submit verified review, inspect list, moderate to hidden -> rating recomputes!
    let (st, rev_new) = http_json(
        addr,
        "POST",
        "/api/products/1/reviews",
        Some(&json!({
            "user_id": 42,
            "rating": 5,
            "title": "Rock-solid daily driver",
            "body": "Tested end-to-end with RizzDB admin console."
        })),
    );
    assert_eq!(st, 201, "{rev_new}");
    assert_eq!(rev_new["verified_purchase"], true);
    let rev_id = rev_new["review_id"].as_i64().unwrap();

    let (st, revs) = http_json(addr, "GET", "/api/products/1/reviews", None);
    assert_eq!(st, 200, "{revs}");
    assert!(
        revs["reviews"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == rev_id)
    );

    let (st, mod_res) = http_json(
        addr,
        "POST",
        &format!("/api/reviews/{rev_id}/moderate"),
        Some(&json!({"status": "hidden"})),
    );
    assert_eq!(st, 200, "{mod_res}");
    assert_eq!(mod_res["status"], "hidden");

    // 6. Customer management: list + PATCH role/status/loyalty_tier.
    let (st, usr_upd) = http_json(
        addr,
        "PATCH",
        "/api/customers/42",
        Some(&json!({"role": "staff", "status": "active", "loyalty_tier": "platinum"})),
    );
    assert_eq!(st, 200, "{usr_upd}");
    let (st, users_res) = http_json(addr, "GET", "/api/customers?q=42", None);
    assert_eq!(st, 200, "{users_res}");
    assert_eq!(users_res["customers"][0]["role"], "staff");
    assert_eq!(users_res["customers"][0]["loyalty_tier"], "platinum");

    // 7. Concurrent hot-SKU checkout contention: set product 2 to stock = 5, race 10 threads
    //    buying qty=1 each -> total committed must never oversell (stock stays >= 0 and
    //    committed_count + final_stock == 5)!
    let (st, p2) = http_json(addr, "GET", "/api/products/2?user_id=42", None);
    assert_eq!(st, 200);
    let p2_stock = p2["product"]["stock"].as_i64().unwrap();
    let delta_to_five = 5 - p2_stock;
    if delta_to_five != 0 {
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/inventory/adjust",
            Some(&json!({
                "product_id": 2,
                "warehouse_id": 1,
                "delta_qty": delta_to_five,
                "reason": "contention_test_setup"
            })),
        );
        assert_eq!(st, 200);
    }

    let mut handles = Vec::new();
    for t in 0..10 {
        handles.push(thread::spawn(move || {
            let (st, _v) = http_json(
                addr,
                "POST",
                "/api/checkout",
                Some(&json!({"user_id": 50 + t, "items": [{"product_id": 2, "qty": 1}]})),
            );
            st == 200
        }));
    }
    let committed: i64 = handles
        .into_iter()
        .map(|h| i64::from(h.join().unwrap()))
        .sum();
    let (st, p2_after) = http_json(addr, "GET", "/api/products/2?user_id=42", None);
    assert_eq!(st, 200);
    let final_stock = p2_after["product"]["stock"].as_i64().unwrap();
    assert!(final_stock >= 0, "stock oversold: {final_stock}");
    assert!(committed >= 1, "at least one checkout must succeed");
    assert_eq!(
        committed + final_stock,
        5,
        "exact inventory conservation under concurrent contention (committed={committed}, final_stock={final_stock})"
    );

    // 8. Product Journey Analytics: ingest live storefront funnel events and verify zero-ETL
    //    analytics over column-primary `product_events` includes both frontend and backend events.
    for (et, path, detail) in [
        ("page_view", "/c/laptops", json!({"page": "store"})),
        (
            "filter_apply",
            "/c/laptops",
            json!({"filter": "brand", "value": "NordTech"}),
        ),
        ("sort_change", "/c/laptops", json!({"sort": "-rating"})),
        ("search", "/", json!({"query": "OLED 64 GB"})),
        ("product_view", "/p/1", json!({"name": "NordTech Pro"})),
        ("add_to_cart", "/p/1", json!({"price_cents": 199900})),
    ] {
        let (st, ev) = http_json(
            addr,
            "POST",
            "/api/events/track",
            Some(&json!({
                "session_id": "test_sess_e2e",
                "user_id": 42,
                "event_type": et,
                "page_path": path,
                "category_id": 1,
                "product_id": 1,
                "detail": detail,
            })),
        );
        assert_eq!(st, 200, "track {et}: {ev}");
        assert_eq!(ev["ok"], true);
    }

    let (st, pa) = http_json(addr, "GET", "/api/analytics/products", None);
    assert_eq!(st, 200, "{pa}");
    assert!(
        pa["kpis"]["total_events"].as_i64().unwrap() > 100,
        "expected seeded + live product_events: {pa}"
    );
    assert_eq!(pa["journey_funnel"].as_array().unwrap().len(), 7);
    assert!(
        pa["top_searches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["label"] == "OLED 64 GB"),
        "expected live tracked search query in top_searches: {pa}"
    );
    let recent = pa["recent_events"].as_array().unwrap();
    assert!(
        recent
            .iter()
            .any(|e| e["session_id"] == "test_sess_e2e" && e["event_type"] == "add_to_cart"),
        "expected live add_to_cart in recent_events: {pa}"
    );
    let breakdown = pa["event_breakdown"].as_array().unwrap();
    for expected in ["purchase", "order_delivered", "review_submit", "search"] {
        assert!(
            breakdown.iter().any(|b| b["event_type"] == expected),
            "missing '{expected}' in event_breakdown: {breakdown:?}"
        );
    }

    // 9. DB-backed zero-state & global FTS typeahead (including SKU + accurate spec matching).
    let (st, z_sug) = http_json(addr, "GET", "/api/suggest", None);
    assert_eq!(st, 200, "{z_sug}");
    assert_eq!(z_sug["zero_state"], true);
    assert_eq!(z_sug["categories"].as_array().unwrap().len(), 8);
    assert_eq!(z_sug["products"].as_array().unwrap().len(), 4);
    let pop_searches = z_sug["popular_searches"].as_array().unwrap();
    assert!(
        !pop_searches.is_empty(),
        "expected DB-backed popular searches in zero-state suggest: {z_sug}"
    );
    assert!(
        pop_searches
            .iter()
            .all(|s| !s["query"].as_str().unwrap_or("").is_empty()
                && s["count"].as_i64().unwrap_or(0) >= 1),
        "invalid popular_searches entries: {pop_searches:?}"
    );

    let (st, lap_sug) = http_json(addr, "GET", "/api/suggest?q=laptop", None);
    assert_eq!(st, 200, "{lap_sug}");
    assert!(
        lap_sug["specs"].as_array().unwrap().is_empty(),
        "searching 'laptop' must not return unrelated specs matched only via category name: {lap_sug}"
    );
    assert!(!lap_sug["categories"].as_array().unwrap().is_empty());
    assert!(!lap_sug["products"].as_array().unwrap().is_empty());

    let (st, oled_sug) = http_json(addr, "GET", "/api/suggest?q=oled", None);
    assert_eq!(st, 200, "{oled_sug}");
    assert!(
        !oled_sug["specs"].as_array().unwrap().is_empty(),
        "searching 'oled' should match Panel: OLED spec: {oled_sug}"
    );

    let prod1_sku = prod1["product"]["sku"].as_str().unwrap();
    let (st, sku_sug) = http_json(addr, "GET", &format!("/api/suggest?q={prod1_sku}"), None);
    assert_eq!(st, 200, "{sku_sug}");
    assert!(
        sku_sug["products"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["sku"] == prod1_sku),
        "searching SKU '{prod1_sku}' must find product via idx_products_fts: {sku_sug}"
    );

    // 10. Automatic demo customer session from RizzDB.
    let (st, sc) = http_json(addr, "GET", "/api/session/customer", None);
    assert_eq!(st, 200, "{sc}");
    let cid = sc["customer"]["id"].as_i64().unwrap();
    assert!(cid >= 1);
    assert!(!sc["customer"]["name"].as_str().unwrap().is_empty());
    let (st, sc2) = http_json(
        addr,
        "GET",
        &format!("/api/session/customer?user_id={cid}"),
        None,
    );
    assert_eq!(st, 200, "{sc2}");
    assert_eq!(sc2["customer"]["id"], cid);

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn admin_keyset_pagination() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();

    let (st_ev, _) = http_json(
        addr,
        "POST",
        "/api/events/track",
        Some(&json!({
            "session_id": "test_sess_drilldown",
            "user_id": 42,
            "event_type": "filter_apply",
            "page_path": "/c/laptops",
            "category_id": 1,
            "product_id": 1,
            "detail": {"filter": "brand", "value": "NordTech"},
        })),
    );
    assert_eq!(st_ev, 200);

    // 11. Keyset cursor pagination (?after= / ?before=, zero OFFSET) across all unified tables,
    //     including composite (stock, id) ordering and FTS relevance rank cursors.
    for (endpoint, list_key) in [
        ("/api/products?view=table&", "products"),
        ("/api/products?view=table&stock=low&", "products"),
        ("/api/products?view=table&q=NordTech&", "products"),
        ("/api/orders?", "orders"),
        ("/api/inventory?", "products"),
        ("/api/inventory?q=NordTech&", "products"),
        ("/api/shipments?", "shipments"),
        ("/api/customers?", "customers"),
        ("/api/reviews?", "reviews"),
    ] {
        let (st1, p1) = http_json(addr, "GET", &format!("{endpoint}limit=5"), None);
        assert_eq!(st1, 200, "{endpoint} p1: {p1}");
        assert_eq!(p1["has_prev"], false, "{endpoint} p1 has_prev: {p1}");
        assert!(
            p1["prev_cursor"].is_null(),
            "{endpoint} p1 prev_cursor: {p1}"
        );
        assert_eq!(p1["has_more"], true, "{endpoint} p1 has_more: {p1}");
        assert!(p1["total"].as_u64().unwrap() > 5, "{endpoint}: {p1}");
        let next1 = p1["next_cursor"].as_str().unwrap();

        let (st2, p2) = http_json(
            addr,
            "GET",
            &format!("{endpoint}limit=5&after={next1}"),
            None,
        );
        assert_eq!(st2, 200, "{endpoint} p2: {p2}");
        assert_eq!(p2["has_prev"], true, "{endpoint} p2 has_prev: {p2}");
        let prev2 = p2["prev_cursor"].as_str().unwrap();

        let ids1: Vec<i64> = p1[list_key]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        let ids2: Vec<i64> = p2[list_key]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids1.len(), 5, "{endpoint} p1 len");
        assert_eq!(ids2.len(), 5, "{endpoint} p2 len");
        for id in &ids2 {
            assert!(
                !ids1.contains(id),
                "{endpoint} page 2 overlapped with page 1: p1={ids1:?} p2={ids2:?}"
            );
        }

        // Backward seek (?before=prev2) must round-trip to the exact page 1 rows with has_prev=false.
        let (st_back, pb) = http_json(
            addr,
            "GET",
            &format!("{endpoint}limit=5&before={prev2}"),
            None,
        );
        assert_eq!(st_back, 200, "{endpoint} back: {pb}");
        assert_eq!(pb["has_prev"], false, "{endpoint} back has_prev: {pb}");
        assert_eq!(pb["has_more"], true, "{endpoint} back has_more: {pb}");
        let ids_back: Vec<i64> = pb[list_key]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(
            ids_back, ids1,
            "{endpoint} ?before round-trip mismatch: expected {ids1:?}, got {ids_back:?}"
        );
    }

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn admin_dashboard_drilldowns() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();

    let (st_ev, _) = http_json(
        addr,
        "POST",
        "/api/events/track",
        Some(&json!({
            "session_id": "test_sess_drilldown",
            "user_id": 42,
            "event_type": "filter_apply",
            "page_path": "/c/laptops",
            "category_id": 1,
            "product_id": 1,
            "detail": {"filter": "brand", "value": "NordTech"},
        })),
    );
    assert_eq!(st_ev, 200);

    // PATCH /api/products/1 & GET /api/customers/42
    let (st, p_upd) = http_json(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({"warranty_months": 36, "reason": "warranty_upgrade"})),
    );
    assert_eq!(st, 200, "{p_upd}");
    let (st, cust42) = http_json(addr, "GET", "/api/customers/42", None);
    assert_eq!(st, 200, "{cust42}");
    assert_eq!(cust42["customer"]["id"], 42);

    // 12. Dashboard drill-down filters & order timestamps.
    let (st, dash) = http_json(addr, "GET", "/api/dashboard?window=7d", None);
    assert_eq!(st, 200, "{dash}");
    let win_start = dash["window_start_ms"].as_i64().unwrap_or(0);
    let bucket_ms = dash["bucket_ms"].as_i64().unwrap_or(0);
    assert!(
        win_start > 0 && bucket_ms > 0,
        "dashboard missing window metadata: {dash}"
    );

    let (st, ord_aw) = http_json(addr, "GET", "/api/orders?status=paid,packed&limit=10", None);
    assert_eq!(st, 200, "{ord_aw}");
    for o in ord_aw["orders"].as_array().unwrap() {
        let s = o["status"].as_str().unwrap();
        assert!(
            matches!(s, "paid" | "packed"),
            "unexpected status in paid,packed filter: {s}"
        );
    }

    let (st, ord_win) = http_json(
        addr,
        "GET",
        &format!(
            "/api/orders?from_ms={win_start}&to_ms={}",
            win_start + 30 * 86_400_000
        ),
        None,
    );
    assert_eq!(st, 200, "{ord_win}");
    assert!(ord_win["orders"].is_array());

    let (st, usr_online) = http_json(addr, "GET", "/api/customers?online=1", None);
    assert_eq!(st, 200, "{usr_online}");
    assert!(
        usr_online["customers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == 42),
        "recently active customer 42 should appear in ?online=1: {usr_online}"
    );

    let (st, usr_ev) = http_json(
        addr,
        "GET",
        &format!("/api/customers?event=explore&from_ms={win_start}"),
        None,
    );
    assert_eq!(st, 200, "{usr_ev}");
    assert!(
        usr_ev["total"].as_u64().unwrap_or(0) >= 1,
        "expected matching customers in ?event=explore: {usr_ev}"
    );
    let (st, usr_ev_42) = http_json(
        addr,
        "GET",
        &format!("/api/customers?q=42&event=explore&from_ms={win_start}"),
        None,
    );
    assert_eq!(st, 200, "{usr_ev_42}");
    assert!(
        usr_ev_42["customers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == 42),
        "customer 42 with filter_apply event should appear in ?q=42&event=explore: {usr_ev_42}"
    );

    let (st, my_ords) = http_json(addr, "GET", "/api/orders?user_id=42", None);
    assert_eq!(st, 200, "{my_ords}");
    if !my_ords["orders"].as_array().unwrap().is_empty() {
        assert!(
            my_ords["orders"][0]["created_at_ms"].as_i64().unwrap_or(0) > 0,
            "customer orders must include created_at_ms: {my_ords}"
        );
    }

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn admin_dashboard_parity_24h() {
    check_dashboard_parity_window("24h", true);
}

#[test]
fn admin_dashboard_parity_7d() {
    check_dashboard_parity_window("7d", false);
}

#[test]
fn admin_dashboard_parity_30d() {
    check_dashboard_parity_window("30d", false);
}

fn check_dashboard_parity_window(win: &str, all_funnel_stages: bool) {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();

    // Seed a live online storefront session so online_users > 0 and all 5 funnel stages are populated.
    for (et, path) in [
        ("page_view", "/c/laptops"),
        ("filter_apply", "/c/laptops"),
        ("product_view", "/p/1"),
        ("add_to_cart", "/p/1"),
    ] {
        let (st, res) = http_json(
            addr,
            "POST",
            "/api/events/track",
            Some(&json!({
                "session_id": "parity_live_sess",
                "user_id": 7,
                "event_type": et,
                "page_path": path,
                "category_id": 1,
                "product_id": 1,
                "detail": {"source": "parity_test"},
            })),
        );
        assert_eq!(st, 200, "track {et}: {res}");
    }

    // 1. Exact Dashboard-to-detail numeric parity across windows (aligned to CET midnight / clock hours).
    let tz_offset_min: i32 = -60;
    let tz_offset_ms: i64 = i64::from(tz_offset_min) * 60_000;
    {
        let (st, dash) = http_json(
            addr,
            "GET",
            &format!("/api/dashboard?window={win}&tz_offset_min={tz_offset_min}"),
            None,
        );
        assert_eq!(st, 200, "dashboard {win}: {dash}");

        let win_start = dash["window_start_ms"].as_i64().unwrap();
        let win_end = dash["window_end_ms"].as_i64().unwrap();
        let online_cutoff = dash["online_cutoff_ms"].as_i64().unwrap();
        let online_end = dash["online_end_ms"].as_i64().unwrap();
        let bucket_ms = dash["bucket_ms"].as_i64().unwrap();
        assert!(win_start < win_end, "{win}: invalid window bounds");
        assert!(online_cutoff < online_end, "{win}: invalid online bounds");
        assert_eq!(
            (win_start - tz_offset_ms).rem_euclid(bucket_ms),
            0,
            "{win}: window_start_ms must align to local midnight / clock hour"
        );
        assert_eq!(
            (win_end - tz_offset_ms).rem_euclid(bucket_ms),
            0,
            "{win}: window_end_ms must align to local midnight / clock hour"
        );

        // Orders & Revenue KPI parity (active = non-cancelled orders in [win_start, win_end)).
        let (st, ord_active) = http_json(
            addr,
            "GET",
            &format!("/api/orders?status=active&from_ms={win_start}&to_ms={win_end}&limit=5"),
            None,
        );
        assert_eq!(st, 200, "{win} orders active: {ord_active}");
        assert_eq!(
            dash["kpis"]["orders"].as_u64().unwrap(),
            ord_active["total"].as_u64().unwrap(),
            "{win}: KPI orders must exactly match /api/orders?status=active total"
        );
        assert_eq!(
            dash["kpis"]["revenue_cents"].as_i64().unwrap(),
            ord_active["total_revenue_cents"].as_i64().unwrap(),
            "{win}: KPI revenue_cents must exactly match /api/orders?status=active total_revenue_cents"
        );

        // Representative populated and zero Revenue Trend chart buckets must match their exact
        // drill-down query, and the full series sum must equal the KPI totals.
        let series = dash["series"].as_array().unwrap();
        assert!(!series.is_empty(), "{win}: series empty");
        let mut bucket_orders_sum = 0u64;
        let mut bucket_rev_sum = 0i64;
        let mut populated_checked = false;
        let mut zero_checked = false;
        for b in series {
            let b_start = b["ts_ms"].as_i64().unwrap();
            let b_end = (b_start + bucket_ms).min(win_end);
            let b_orders = b["orders"].as_u64().unwrap();
            let b_rev = b["revenue_cents"].as_i64().unwrap();
            bucket_orders_sum += b_orders;
            bucket_rev_sum += b_rev;

            let is_populated = b_orders > 0 || b_rev != 0;
            if (is_populated && !populated_checked) || (!is_populated && !zero_checked) {
                if is_populated {
                    populated_checked = true;
                } else {
                    zero_checked = true;
                }
                let (st, b_detail) = http_json(
                    addr,
                    "GET",
                    &format!("/api/orders?status=active&from_ms={b_start}&to_ms={b_end}&limit=1"),
                    None,
                );
                assert_eq!(st, 200, "{win} bucket {b_start}: {b_detail}");
                assert_eq!(
                    b_orders,
                    b_detail["total"].as_u64().unwrap(),
                    "{win}: bucket {b_start} orders mismatch"
                );
                assert_eq!(
                    b_rev,
                    b_detail["total_revenue_cents"].as_i64().unwrap(),
                    "{win}: bucket {b_start} revenue_cents mismatch"
                );
            }
        }
        assert_eq!(
            bucket_orders_sum,
            dash["kpis"]["orders"].as_u64().unwrap(),
            "{win}: sum of series bucket orders must equal KPI orders"
        );
        assert_eq!(
            bucket_rev_sum,
            dash["kpis"]["revenue_cents"].as_i64().unwrap(),
            "{win}: sum of series bucket revenue must equal KPI revenue_cents"
        );

        // Pending fulfillment & low stock parity.
        let (st, pend) = http_json(addr, "GET", "/api/orders?status=paid,packed&limit=1", None);
        assert_eq!(st, 200);
        assert_eq!(
            dash["kpis"]["pending_fulfillment"].as_u64().unwrap(),
            pend["total"].as_u64().unwrap(),
            "{win}: pending_fulfillment mismatch"
        );
        let (st, low) = http_json(
            addr,
            "GET",
            "/api/products?view=table&stock=low&limit=1",
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(
            dash["kpis"]["low_stock_count"].as_u64().unwrap(),
            low["total"].as_u64().unwrap(),
            "{win}: low_stock_count mismatch"
        );

        // Online users parity ([online_cutoff, online_end)).
        let (st, online) = http_json(
            addr,
            "GET",
            &format!("/api/customers?online=1&from_ms={online_cutoff}&to_ms={online_end}&limit=5"),
            None,
        );
        assert_eq!(st, 200, "{win} online: {online}");
        assert_eq!(
            dash["kpis"]["online_users"].as_u64().unwrap(),
            online["total"].as_u64().unwrap(),
            "{win}: online_users must exactly match /api/customers?online=1 total"
        );

        // Funnel stage customer counts must match /api/customers?event=<stage> (all 5 stages on
        // 24h, boundary stages on 7d/30d).
        for (s_idx, stage) in dash["funnel"].as_array().unwrap().iter().enumerate() {
            if !all_funnel_stages && s_idx != 0 && s_idx != 4 {
                continue;
            }
            let key = stage["key"].as_str().unwrap();
            let expected_customers = stage["customers"].as_u64().unwrap();
            let (st, c_res) = http_json(
                addr,
                "GET",
                &format!("/api/customers?event={key}&from_ms={win_start}&to_ms={win_end}&limit=5"),
                None,
            );
            assert_eq!(st, 200, "{win} funnel {key}: {c_res}");
            assert_eq!(
                expected_customers,
                c_res["total"].as_u64().unwrap(),
                "{win}: funnel stage '{key}' customers mismatch (dashboard={expected_customers}, detail={})",
                c_res["total"]
            );
        }

        // Dashboard query-plan & row-bound guarantees:
        // - Orders KPI/series pushed into SQL (<= 2 * bucket_count rows, no unused `id` column).
        // - Funnel session & customer aggregation pushed into SQL (<= 5 rows each).
        // - Low-stock count answered directly by `idx_products_stock_bands` (`FacetPath::Bitmap`, 0 row fetches).
        let queries = dash["queries"].as_array().unwrap();
        assert!(
            queries.len() >= 8,
            "{win}: expected >= 8 recorded dashboard queries, got {}",
            queries.len()
        );
        let ord_trace = &queries[0];
        let ord_sql = ord_trace["sql"].as_str().unwrap();
        assert!(
            ord_sql.contains("GROUP BY bkt"),
            "{win}: orders query should aggregate buckets in SQL: {ord_sql}"
        );
        assert!(
            ord_trace["rows"].as_u64().unwrap() <= (series.len() * 2) as u64,
            "{win}: orders query returned too many rows: {ord_trace}"
        );
        let ord_plan = ord_trace["plan"].as_str().unwrap_or("");
        assert!(
            !ord_plan.contains("TableColumnsScan o")
                && (ord_plan.contains("orders") || ord_plan.contains("idx_orders_created_at")),
            "{win}: orders derived table should flatten onto `orders`: {ord_trace}"
        );
        let funnel_traces: Vec<_> = queries
            .iter()
            .filter(|q| {
                q["sql"]
                    .as_str()
                    .unwrap_or("")
                    .contains("GROUP BY max_stage")
            })
            .collect();
        assert_eq!(
            funnel_traces.len(),
            2,
            "{win}: expected 2 SQL-aggregated funnel queries, got {funnel_traces:?}"
        );
        for ft in funnel_traces {
            assert!(
                ft["rows"].as_u64().unwrap() <= 5,
                "{win}: funnel query must return <= 5 stage rows: {ft}"
            );
        }
        let low_stock_trace = queries
            .iter()
            .find(|q| q["sql"].as_str().unwrap_or("").contains("(low_stock)"))
            .expect("low_stock facet trace missing");
        assert_eq!(
            low_stock_trace["plan"].as_str(),
            Some("FacetPath::Bitmap"),
            "{win}: low_stock_count must use banded bitmap index: {low_stock_trace}"
        );
        assert_eq!(
            low_stock_trace["rows_fetched"].as_u64(),
            Some(0),
            "{win}: low_stock_count must fetch 0 table rows on exact band boundary stock < 11: {low_stock_trace}"
        );
    }

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn admin_full_editing_and_category_facets() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();

    // 2. Full Product editing (including brand/manufacturer, SKU, category, color, warranty, tags, JSON specs, stock).
    let (st, p1_before) = http_json(addr, "GET", "/api/products/1?view=manage", None);
    assert_eq!(st, 200, "{p1_before}");
    assert!(
        p1_before["product"]["specs"].is_object(),
        "manage view must return specs"
    );
    assert!(
        !p1_before["brands"].as_array().unwrap().is_empty(),
        "manage view must return brand options"
    );
    let init_stock = p1_before["product"]["stock"].as_i64().unwrap();

    let (st, p1_patch) = http_json(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({
            "sku": "RIZZ-EDITED-001",
            "name": "Apex Pro Studio 16 Edited",
            "brand": "AetherTech",
            "category_id": 1,
            "price_cents": 249900,
            "warranty_months": 48,
            "color": "Ocean Blue",
            "tags": "edited workstation oled studio",
            "specs": {
                "cpu": "Ryzen 9",
                "gpu": "RTX 4080",
                "panel": "OLED",
                "ram_gb": 64,
                "storage_gb": 2048,
                "touchscreen": true,
                "backlit_kbd": true
            },
            "stock_delta": 5,
            "warehouse_id": 1,
            "reason": "full_editor_test"
        })),
    );
    assert_eq!(st, 200, "PATCH product 1: {p1_patch}");

    let (st, p1_after) = http_json(addr, "GET", "/api/products/1?view=manage", None);
    assert_eq!(st, 200, "{p1_after}");
    assert_eq!(p1_after["product"]["sku"], "RIZZ-EDITED-001");
    assert_eq!(p1_after["product"]["name"], "Apex Pro Studio 16 Edited");
    assert_eq!(p1_after["product"]["brand"], "AetherTech");
    assert_eq!(p1_after["product"]["price_cents"], 249900);
    assert_eq!(p1_after["product"]["warranty_months"], 48);
    assert_eq!(p1_after["product"]["color"], "Ocean Blue");
    assert_eq!(
        p1_after["product"]["tags"],
        "edited workstation oled studio"
    );
    assert_eq!(p1_after["product"]["stock"], init_stock + 5);
    assert_eq!(p1_after["product"]["specs"]["cpu"], "Ryzen 9");
    assert_eq!(p1_after["product"]["specs"]["ram_gb"], 64);
    assert_eq!(p1_after["product"]["specs"]["touchscreen"], true);

    // 3. Full Customer editing (name, email, city, country, address, role, status, loyalty_tier).
    let (st, c_patch) = http_json(
        addr,
        "PATCH",
        "/api/customers/7",
        Some(&json!({
            "name": "Eva Kralova",
            "email": "eva.kralova@example.test",
            "city": "Brno",
            "country": "Czechia",
            "address": "Masarykova 42",
            "role": "staff",
            "status": "active",
            "loyalty_tier": "gold"
        })),
    );
    assert_eq!(st, 200, "PATCH customer 7: {c_patch}");

    let (st, c_after) = http_json(addr, "GET", "/api/customers/7", None);
    assert_eq!(st, 200, "{c_after}");
    assert_eq!(c_after["customer"]["name"], "Eva Kralova");
    assert_eq!(c_after["customer"]["email"], "eva.kralova@example.test");
    assert_eq!(c_after["customer"]["city"], "Brno");
    assert_eq!(c_after["customer"]["country"], "Czechia");
    assert_eq!(c_after["customer"]["address"], "Masarykova 42");
    assert_eq!(c_after["customer"]["role"], "staff");
    assert_eq!(c_after["customer"]["status"], "active");
    assert_eq!(c_after["customer"]["loyalty_tier"], "gold");

    // 4. Category facet scoping: unfiltered catalog includes `facets.categories`, scoped category omits it.
    let (st, cat_all) = http_json(addr, "GET", "/api/products?limit=4", None);
    assert_eq!(st, 200, "{cat_all}");
    assert!(
        cat_all["facets"]["categories"].is_array(),
        "unfiltered /api/products should include facets.categories: {cat_all}"
    );
    let (st, cat_scoped) = http_json(
        addr,
        "GET",
        "/api/products?category=1&brand=AetherTech&limit=4",
        None,
    );
    assert_eq!(st, 200, "{cat_scoped}");
    assert!(
        cat_scoped["facets"].get("categories").is_none(),
        "category-scoped /api/products must omit facets.categories: {cat_scoped}"
    );
    assert!(
        cat_scoped["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == 1),
        "updated brand 'AetherTech' on product 1 must be discoverable via catalog filter: {cat_scoped}"
    );

    // 5. Failing API queries (HTTP 400/503) still record their DB span in OTel traces.
    let (err_st, err_body) = http_json(
        addr,
        "POST",
        "/api/sql",
        Some(&json!({"sql": "SELECT * FROM missing_trace_test_table"})),
    );
    assert_eq!(err_st, 400, "expected 400 for missing table: {err_body}");
    let mut found_error_span = false;
    for _ in 0..30 {
        let (st, traces_resp) = http_json(addr, "GET", "/api/otel/traces?limit=50", None);
        if st == 200
            && let Some(arr) = traces_resp["traces"].as_array()
            && let Some(t) = arr.iter().find(|t| {
                t["route"].as_str() == Some("POST /api/sql")
                    && t["http_status"].as_u64() == Some(400)
            })
        {
            let tid = t["trace_id"].as_str().unwrap();
            let (dst, detail) = http_json(addr, "GET", &format!("/api/otel/traces/{tid}"), None);
            if dst == 200
                && let Some(spans) = detail["spans"].as_array()
                && spans
                    .iter()
                    .any(|s| s["name"].as_str() == Some("rizzdb.sql"))
            {
                found_error_span = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        found_error_span,
        "expected failing POST /api/sql HTTP 400 trace to include a rizzdb.sql DB span"
    );

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn admin_write_auth_bounds_url_validation_and_sql_limits() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());

    // 1. Fail-closed when no admin token is configured: every admin write route returns 403.
    let srv_closed = DemoHttpServer::bind_with_options(
        "127.0.0.1:0",
        Arc::clone(&app),
        rizzdb_demo_shop::http::default_assets_dir(),
        None,
    )
    .unwrap();
    let closed_addr = srv_closed.local_addr();
    for (method, path, body) in [
        ("PATCH", "/api/products/1", json!({"name": "Hacked"})),
        ("PATCH", "/api/customers/42", json!({"role": "admin"})),
        (
            "POST",
            "/api/orders/1/transition",
            json!({"to_status": "paid"}),
        ),
        (
            "POST",
            "/api/inventory/adjust",
            json!({"product_id": 1, "delta_qty": 1}),
        ),
        (
            "POST",
            "/api/shipments/1/status",
            json!({"status": "delivered"}),
        ),
        (
            "POST",
            "/api/reviews/1/moderate",
            json!({"status": "hidden"}),
        ),
    ] {
        let (st, resp) = http_json_with_header(
            closed_addr,
            method,
            path,
            Some(&body),
            Some("X-Admin-Token: any"),
        );
        assert_eq!(st, 403, "{method} {path} must fail closed: {resp}");
    }
    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv_closed.shutdown();

    // 2. With an admin token configured: missing/wrong token returns 403; valid Bearer token works
    //    and strict length bounds reject oversized fields with 400.
    let srv = bind_admin_test_server(Arc::clone(&app));
    let addr = srv.local_addr();
    let (st_no_tok, _) = http_json_with_header(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({"name": "NoToken"})),
        None,
    );
    assert_eq!(st_no_tok, 403);
    let (st_bad_tok, _) = http_json_with_header(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({"name": "BadToken"})),
        Some("X-Admin-Token: wrong-token"),
    );
    assert_eq!(st_bad_tok, 403);

    let bearer = format!("Authorization: Bearer {TEST_ADMIN_TOKEN}");
    let (st_ok, _) = http_json_with_header(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({"name": "Authorized Rename"})),
        Some(&bearer),
    );
    assert_eq!(st_ok, 200);

    // Oversized fields are rejected with 400 even when authorized.
    let (st_big_name, _) = http_json_with_header(
        addr,
        "PATCH",
        "/api/products/1",
        Some(&json!({"name": "a".repeat(250)})),
        Some(&bearer),
    );
    assert_eq!(st_big_name, 400);
    let (st_big_addr, _) = http_json_with_header(
        addr,
        "PATCH",
        "/api/customers/42",
        Some(&json!({"address": "x".repeat(600)})),
        Some(&bearer),
    );
    assert_eq!(st_big_addr, 400);
    let (st_big_reason, _) = http_json_with_header(
        addr,
        "POST",
        "/api/inventory/adjust",
        Some(&json!({"product_id": 1, "delta_qty": 1, "reason": "r".repeat(250)})),
        Some(&bearer),
    );
    assert_eq!(st_big_reason, 400);

    // 3. Unsafe page_path URLs (javascript:, protocol-relative, external) are blocked with 400.
    for bad_path in [
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "//evil.example/phish",
        "https://evil.example/x",
        "/ok\nSet-Cookie: bad=1",
        "/ok\"onclick=alert(1)",
    ] {
        let (st, resp) = http_json_with_header(
            addr,
            "POST",
            "/api/events/track",
            Some(&json!({
                "session_id": "sess-sec",
                "event_type": "page_view",
                "page_path": bad_path,
            })),
            None,
        );
        assert_eq!(
            st, 400,
            "disallowed page_path {bad_path:?} must be rejected: {resp}"
        );
    }
    let (st_good_path, _) = http_json_with_header(
        addr,
        "POST",
        "/api/events/track",
        Some(&json!({
            "session_id": "sess-sec",
            "event_type": "page_view",
            "page_path": "/p/1?ref=home",
        })),
        None,
    );
    assert_eq!(st_good_path, 200);

    // 4. SQL playground enforces max query length (16 KiB).
    let huge_sql = format!("SELECT '{}'", "a".repeat(20_000));
    let (st_sql_big, _) = http_json_with_header(
        addr,
        "POST",
        "/api/sql",
        Some(&json!({"sql": huge_sql})),
        None,
    );
    assert_eq!(st_sql_big, 400);

    KEEP_ALIVE.with(|s| *s.borrow_mut() = None);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}
