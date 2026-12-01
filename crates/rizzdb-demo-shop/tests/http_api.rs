//! End-to-end HTTP integration tests for the Demo E-shop.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use rizzdb_demo_shop::http::DemoHttpServer;
use rizzdb_demo_shop::seed::{Scale, open_or_create, seed_database};
use rizzdb_demo_shop::shop::ShopApp;
use serde_json::json;

fn http_raw(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> (u16, String) {
    let body_str = body.map(ToString::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body_str}",
        body_str.len()
    );
    writer.write_all(req.as_bytes()).unwrap();
    writer.flush().unwrap();

    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr).unwrap();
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
    reader.read_exact(&mut buf).unwrap();
    (status, String::from_utf8(buf).unwrap())
}

fn http_json(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> (u16, serde_json::Value) {
    let (st, s) = http_raw(reader, writer, method, path, body);
    (st, serde_json::from_str(&s).unwrap())
}

#[test]
fn demo_shop_end_to_end_storefront_checkout_analytics_and_sql() {
    let dir = tempfile::tempdir().unwrap();
    let (db, events) = open_or_create(dir.path()).unwrap();
    seed_database(&db, &events, Scale::Small).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = DemoHttpServer::bind("127.0.0.1:0", Arc::clone(&app)).unwrap();

    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // 1. UI HTML loads cleanly.
    let (st, html) = http_raw(&mut reader, &mut writer, "GET", "/", None);
    assert_eq!(st, 200);
    assert!(html.contains("RizzDB Demo Shop"));

    // 2. Health endpoint.
    let (st, v) = http_json(&mut reader, &mut writer, "GET", "/api/health", None);
    assert_eq!(st, 200);
    assert_eq!(v["stats"]["products"], 1000);
    assert_eq!(v["stats"]["orders"], 3000);

    // 3. Faceted product catalog search + sort + pagination.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&in_stock=true&sort=price_asc&limit=5",
        None,
    );
    assert_eq!(st, 200);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert!(items[0]["price_cents"].as_i64().unwrap() <= items[1]["price_cents"].as_i64().unwrap());
    assert!(!v["facets"]["brands"].as_array().unwrap().is_empty());
    assert!(!v["queries"].as_array().unwrap().is_empty());

    // 4. Product detail (records view event) + transactional checkout decrements stock.
    let pid = items[0]["id"].as_i64().unwrap();
    let stock_before = items[0]["stock"].as_i64().unwrap();
    assert!(stock_before >= 1);

    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products/{pid}?user_id=42"),
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v["product"]["id"], pid);

    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/checkout",
        Some(&json!({"user_id": 42, "items": [{"product_id": pid, "qty": 1}]})),
    );
    assert_eq!(st, 200);
    let new_order_id = v["order_id"].as_i64().unwrap();
    assert!(new_order_id > 3000);

    // Verify stock decremented by 1.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products/{pid}?user_id=42"),
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v["product"]["stock"].as_i64().unwrap(), stock_before - 1);

    // 5. Insufficient stock rolls back cleanly with HTTP 409.
    let (st, _) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/checkout",
        Some(&json!({"user_id": 42, "items": [{"product_id": pid, "qty": 999999}]})),
    );
    assert_eq!(st, 409);

    // 6. User orders show the newly placed order.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/orders?user_id=42",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v["orders"][0]["id"], new_order_id);

    // 7. Analytics & 12x8 cohorts.
    let (st, v) = http_json(&mut reader, &mut writer, "GET", "/api/analytics", None);
    assert_eq!(st, 200, "analytics error: {v}");
    assert_eq!(v["by_category"].as_array().unwrap().len(), 8);
    assert_eq!(v["top_products"].as_array().unwrap().len(), 10);
    assert_eq!(v["funnel"].as_array().unwrap().len(), 4);
    assert_eq!(v["cohort"]["rows"].as_array().unwrap().len(), 12);

    // 8. Read-only SQL playground allows SELECT/EXPLAIN and rejects writes.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/sql",
        Some(&json!({"sql": "SELECT COUNT(*) AS c FROM categories"})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["rows"][0][0], 8);

    let (st, _) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/sql",
        Some(&json!({"sql": "DROP TABLE products"})),
    );
    assert_eq!(st, 400);

    drop(reader);
    drop(writer);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}
