//! End-to-end HTTP integration tests for the Demo E-shop (disjunctive faceting, typeahead,
//! checkout, analytics, and SQL playground).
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
// Test fixture files live outside deterministic simulation (ADR-0011).
#[allow(clippy::disallowed_methods)]
fn demo_shop_end_to_end_disjunctive_facets_typeahead_checkout_and_analytics() {
    let dir = tempfile::tempdir().unwrap();
    let assets_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(assets_dir.path().join("shop")).unwrap();
    std::fs::write(
        assets_dir.path().join("shop/styles.css"),
        ".inspector { color: #111; }\n",
    )
    .unwrap();
    std::fs::write(
        assets_dir.path().join("shop/app.js"),
        "window.__RIZZ_SHOP__ = '/api/suggest';\n",
    )
    .unwrap();

    let (db, events) = open_or_create(dir.path()).unwrap();
    seed_database(&db, &events, Scale::Small).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = DemoHttpServer::bind_with_assets(
        "127.0.0.1:0",
        Arc::clone(&app),
        assets_dir.path().to_path_buf(),
    )
    .unwrap();

    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // 1. Static storefront assets & SPA routes load cleanly from disk.
    for spa_path in ["/", "/analytics", "/sql", "/orders", "/c/laptops", "/p/1"] {
        let (st, html) = http_raw(&mut reader, &mut writer, "GET", spa_path, None);
        assert_eq!(st, 200, "SPA route {spa_path}");
        assert!(html.contains("RizzShop"));
    }
    let (st, css) = http_raw(&mut reader, &mut writer, "GET", "/styles.css", None);
    assert_eq!(st, 200);
    assert!(css.contains(".inspector"));
    let (st, js) = http_raw(&mut reader, &mut writer, "GET", "/app.js", None);
    assert_eq!(st, 200);
    assert!(js.contains("/api/suggest"));

    // Updating the bundle on disk is immediately reflected without restarting Rust.
    std::fs::write(
        assets_dir.path().join("shop/app.js"),
        "window.__RIZZ_SHOP__ = '/api/suggest?v=2';\n",
    )
    .unwrap();
    let (st, js_v2) = http_raw(&mut reader, &mut writer, "GET", "/app.js", None);
    assert_eq!(st, 200);
    assert!(js_v2.contains("v=2"));

    // 2. Health endpoint.
    let (st, v) = http_json(&mut reader, &mut writer, "GET", "/api/health", None);
    assert_eq!(st, 200);
    assert_eq!(v["stats"]["products"], 1000);
    assert_eq!(v["stats"]["orders"], 3000);

    // 3. Categories endpoint: all 8 categories have 17 facets (>= 10) across mixed widget types.
    let (st, cats) = http_json(&mut reader, &mut writer, "GET", "/api/categories", None);
    assert_eq!(st, 200);
    let cat_arr = cats["categories"].as_array().unwrap();
    assert_eq!(cat_arr.len(), 8);
    for c in cat_arr {
        assert_eq!(c["facet_count"].as_u64().unwrap(), 17);
        assert_eq!(c["text_facets"].as_array().unwrap().len(), 6);
        assert_eq!(c["num_facets"].as_array().unwrap().len(), 2);
        assert_eq!(c["bool_facets"].as_array().unwrap().len(), 3);
        assert!(c["product_count"].as_u64().unwrap() > 0);
    }

    // 4. Native roaring-bitmap disjunctive faceting invariants:
    //    (a) Selecting brand=NordTech in Laptops keeps Aether's count intact (disjunctive!)
    //        and executes on RizzDB's native Bitmap path.
    let (st, v1) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&brand=NordTech&limit=24",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v1["facet_path"], "Bitmap");
    let items1 = v1["items"].as_array().unwrap();
    assert!(!items1.is_empty());
    for it in items1 {
        assert_eq!(it["category_id"], 1);
        assert_eq!(it["brand"], "NordTech");
        assert_eq!(it["specs"].as_array().unwrap().len(), 11);
    }
    let brands1 = v1["facets"]["brands"].as_array().unwrap();
    let cnt_nord = brands1.iter().find(|b| b["value"] == "NordTech").unwrap()["count"]
        .as_u64()
        .unwrap();
    let cnt_aether = brands1.iter().find(|b| b["value"] == "Aether").unwrap()["count"]
        .as_u64()
        .unwrap();
    assert_eq!(cnt_nord, v1["total"].as_u64().unwrap());
    assert!(
        cnt_aether > 0,
        "disjunctive brand facet must retain non-zero sibling counts"
    );

    //    (b) Selecting brand=NordTech,Aether unions them (OR within facet) so total == cnt_nord + cnt_aether!
    let (st, v2) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&brand=NordTech,Aether&limit=50",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v2["facet_path"], "Bitmap");
    assert_eq!(v2["total"].as_u64().unwrap(), cnt_nord + cnt_aether);

    //    (c) Cross-facet AND + multi-select chips (s2) + numeric range (min_n1/max_n1) + bool (b1).
    let (st, v3) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&s2=32+GB,64+GB&min_n1=14&max_n1=16&b1=true&sort=price&limit=5",
        None,
    );
    assert_eq!(st, 200);
    let items3 = v3["items"].as_array().unwrap();
    assert!(!items3.is_empty());
    if items3.len() >= 2 {
        assert!(
            items3[0]["price_cents"].as_i64().unwrap()
                <= items3[1]["price_cents"].as_i64().unwrap()
        );
    }

    //    (d) Standard field / -field sort modes (-price, -rating, id).
    let (st, v_pdesc) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&sort=-price&limit=5",
        None,
    );
    assert_eq!(st, 200);
    let pdesc_items = v_pdesc["items"].as_array().unwrap();
    assert!(pdesc_items.len() >= 2);
    assert!(
        pdesc_items[0]["price_cents"].as_i64().unwrap()
            >= pdesc_items[1]["price_cents"].as_i64().unwrap()
    );

    let (st, v_rdesc) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&sort=-rating&limit=5",
        None,
    );
    assert_eq!(st, 200);
    let rdesc_items = v_rdesc["items"].as_array().unwrap();
    assert!(rdesc_items.len() >= 2);
    assert!(
        rdesc_items[0]["rating_tenths"].as_i64().unwrap()
            >= rdesc_items[1]["rating_tenths"].as_i64().unwrap()
    );

    let (st, v_id) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=1&sort=id&limit=5",
        None,
    );
    assert_eq!(st, 200);
    let id_items = v_id["items"].as_array().unwrap();
    assert!(id_items.len() >= 2);
    assert!(id_items[0]["id"].as_i64().unwrap() < id_items[1]["id"].as_i64().unwrap());
    // Disjunctive check on s2: "16 GB" must still have a non-zero count even though 32 GB & 64 GB are selected!
    let s2_counts = v3["facets"]["text"]["s2"].as_array().unwrap();
    let cnt_16gb = s2_counts.iter().find(|x| x["value"] == "16 GB").unwrap()["count"]
        .as_u64()
        .unwrap();
    assert!(
        cnt_16gb > 0,
        "disjunctive s2 facet must still count sibling RAM values"
    );

    // 5. Grouped typeahead / autocomplete (/api/suggest).
    let (st, sug) = http_json(&mut reader, &mut writer, "GET", "/api/suggest?q=oled", None);
    assert_eq!(st, 200);
    assert!(!sug["specs"].as_array().unwrap().is_empty());
    assert!(!sug["products"].as_array().unwrap().is_empty());

    let (st, sug2) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/suggest?q=nordtech",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(sug2["brands"][0]["brand"], "NordTech");

    // 6. Native FTS multi-token search (BM25 + hyphen folding + typo tolerance) with disjunctive facets.
    let (st, vs) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?q=nordtech+oled&limit=10",
        None,
    );
    assert_eq!(st, 200);
    // Phase 63: the full-text match restricts the bitmap facet request itself.
    assert_eq!(vs["facet_path"], "FTS+Bitmap");
    assert!(vs["total"].as_u64().unwrap() > 0);
    // The total is exact: the brand counts add up to it (one brand per product).
    let brand_sum: u64 = vs["facets"]["brands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["count"].as_u64().unwrap())
        .sum();
    assert_eq!(brand_sum, vs["total"].as_u64().unwrap());

    // Hyphen folding: "wifi" must match "Wi-Fi 7" / "Wi-Fi 6E" products!
    let (st, v_wifi) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?q=wifi&limit=10",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v_wifi["facet_path"], "FTS+Bitmap");
    assert!(
        v_wifi["total"].as_u64().unwrap() > 0,
        "FTS query 'wifi' must match hyphenated 'Wi-Fi' products"
    );

    // Typo tolerance: "nordtch" (1 missing char) must match "NordTech" products!
    let (st, v_typo) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?q=nordtch&limit=10",
        None,
    );
    assert_eq!(st, 200);
    assert!(
        v_typo["total"].as_u64().unwrap() > 0,
        "FTS typo query 'nordtch' must match 'NordTech' products"
    );

    // A search that names a category finds it in the products' full-text indexed `tags`
    // ("laptop" is in no product name; Phase 63: plurals are stemmed).
    let (st, v_cat) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?q=Laptops&limit=10",
        None,
    );
    assert_eq!(st, 200);
    assert!(
        v_cat["total"].as_u64().unwrap() > 0,
        "'laptops' lists the laptops"
    );
    assert!(
        v_cat["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["category_id"] == 1)
    );
    let (st, v_cat_text) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?q=nordtech+keyboard&limit=10",
        None,
    );
    assert_eq!(st, 200);
    assert!(v_cat_text["total"].as_u64().unwrap() > 0);
    assert!(
        v_cat_text["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| { p["category_id"] == 4 && p["brand"] == "NordTech" })
    );
    let (st, sug_cat) = http_json(&mut reader, &mut writer, "GET", "/api/suggest?q=ssd", None);
    assert_eq!(st, 200);
    let sug_products = sug_cat["products"].as_array().unwrap();
    assert!(
        !sug_products.is_empty(),
        "typeahead for a category word shows its products"
    );
    assert!(sug_products.iter().all(|p| p["category_id"] == 5));

    // Category-scoped typeahead intersects FTS with the category bitmap inside RizzDB.
    let (st, sug_scoped) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/suggest?q=nordtech&category=8",
        None,
    );
    assert_eq!(st, 200);
    let scoped_products = sug_scoped["products"].as_array().unwrap();
    assert!(
        !scoped_products.is_empty(),
        "category-scoped typeahead must find matching products in category 8"
    );
    assert!(
        scoped_products
            .iter()
            .all(|p| p["category_id"] == 8 && p["brand"] == "NordTech")
    );

    // "Featured" lists in-stock products first: the page that holds the boundary has in-stock
    // products, then sold-out ones, each part by rating (descending).
    let (st, first) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?limit=50",
        None,
    );
    assert_eq!(st, 200);
    let in_stock_total = first["facets"]["in_stock"]["true"].as_u64().unwrap();
    let sold_out_total = first["facets"]["in_stock"]["false"].as_u64().unwrap();
    assert!(
        in_stock_total > 0 && sold_out_total > 0,
        "the seed has both"
    );
    assert!(
        first["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["in_stock"] == true)
    );
    let page = in_stock_total / 50 + 1;
    let (st, edge) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products?limit=50&page={page}"),
        None,
    );
    assert_eq!(st, 200);
    let items = edge["items"].as_array().unwrap();
    let flags: Vec<bool> = items
        .iter()
        .map(|p| p["in_stock"].as_bool().unwrap())
        .collect();
    let in_stock_here = usize::try_from(in_stock_total % 50).unwrap();
    assert!(flags[..in_stock_here].iter().all(|f| *f), "{flags:?}");
    assert!(flags[in_stock_here..].iter().all(|f| !*f), "{flags:?}");
    for part in [&items[..in_stock_here], &items[in_stock_here..]] {
        let ratings: Vec<i64> = part
            .iter()
            .map(|p| p["rating_tenths"].as_i64().unwrap())
            .collect();
        assert!(ratings.windows(2).all(|w| w[0] >= w[1]), "{ratings:?}");
    }

    // 7. Product detail (records view event) + transactional checkout decrements stock.
    let (st, stock_page) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?in_stock=true&limit=1",
        None,
    );
    assert_eq!(st, 200);
    let pid = stock_page["items"][0]["id"].as_i64().unwrap();
    let stock_before = stock_page["items"][0]["stock"].as_i64().unwrap();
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
    assert_eq!(v["product"]["specs"].as_array().unwrap().len(), 11);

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

    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products/{pid}?user_id=42"),
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v["product"]["stock"].as_i64().unwrap(), stock_before - 1);

    // 8. Insufficient stock rolls back cleanly with HTTP 409.
    let (st, _) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/checkout",
        Some(&json!({"user_id": 42, "items": [{"product_id": pid, "qty": 999999}]})),
    );
    assert_eq!(st, 409);

    // 9. User orders show the newly placed order.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/orders?user_id=42",
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v["orders"][0]["id"], new_order_id);

    // 10. Analytics & 12x8 cohorts.
    let (st, v) = http_json(&mut reader, &mut writer, "GET", "/api/analytics", None);
    assert_eq!(st, 200, "analytics error: {v}");
    assert_eq!(v["by_category"].as_array().unwrap().len(), 8);
    assert_eq!(v["top_products"].as_array().unwrap().len(), 10);
    assert_eq!(v["funnel"].as_array().unwrap().len(), 4);
    assert_eq!(v["cohort"]["rows"].as_array().unwrap().len(), 12);

    // 11. Read-only SQL playground allows SELECT/EXPLAIN and rejects writes.
    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/sql",
        Some(&json!({"sql": "SELECT COUNT(*) AS c FROM categories"})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["rows"][0][0], 8);

    let (st, v) = http_json(
        &mut reader,
        &mut writer,
        "POST",
        "/api/sql",
        Some(&json!({
            "sql": "SELECT specs->>'processor' AS cpu, specs->>'ram' AS ram, COUNT(*) AS cnt \
                    FROM products WHERE category_id = 1 \
                    GROUP BY specs->>'processor', specs->>'ram' \
                    ORDER BY cnt DESC LIMIT 5"
        })),
    );
    assert_eq!(st, 200, "JSON path SQL error: {v}");
    let json_rows = v["rows"].as_array().unwrap();
    assert!(!json_rows.is_empty(), "expected laptop spec groups: {v}");
    assert!(
        json_rows[0][0].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty cpu text: {v}"
    );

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

#[test]
fn memory_endpoint_reports_rss_the_open_time_and_a_stable_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let (db, events) = open_or_create(dir.path()).unwrap();
    seed_database(&db, &events, Scale::Small).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = DemoHttpServer::bind("127.0.0.1:0", Arc::clone(&app)).unwrap();
    // The first recorded open time is the one reported (the only test of this binary that
    // records one).
    rizzdb_demo_shop::http::record_open_ms(12.5);
    rizzdb_demo_shop::http::record_open_ms(99.0);
    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    let (st, a) = http_json(&mut reader, &mut writer, "GET", "/api/memory", None);
    assert_eq!(st, 200);
    assert_eq!(a["open_ms"], 12.5);
    assert!(a["cpus"].as_u64().unwrap() >= 1, "{a}");
    if cfg!(target_os = "linux") && !a["cgroup"].is_null() {
        assert!(a["cgroup"]["current"].as_u64().unwrap() > 0, "{a}");
    }
    let (_, b) = http_json(&mut reader, &mut writer, "GET", "/api/memory", None);
    assert_eq!(a["instance"], b["instance"]);
    assert!(a["instance"].as_str().unwrap().contains('-'));
    if cfg!(target_os = "linux") {
        let rss = b["rss_bytes"].as_u64().unwrap();
        let peak = b["peak_rss_bytes"].as_u64().unwrap();
        assert!(rss > 0 && peak >= rss, "{b}");
    }
}

#[test]
fn missing_assets_directory_returns_503_fallback_while_api_stays_up() {
    let dir = tempfile::tempdir().unwrap();
    let missing_assets = dir.path().join("nonexistent-assets");
    let (db, events) = open_or_create(dir.path()).unwrap();
    seed_database(&db, &events, Scale::Small).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv =
        DemoHttpServer::bind_with_assets("127.0.0.1:0", Arc::clone(&app), missing_assets).unwrap();

    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    for ui_path in [
        "/",
        "/styles.css",
        "/app.js",
        "/monitoring",
        "/otel.css",
        "/otel.js",
    ] {
        let (st, body) = http_raw(&mut reader, &mut writer, "GET", ui_path, None);
        assert_eq!(st, 503, "expected 503 for missing asset on {ui_path}");
        assert!(
            body.contains("npm run build") && body.contains("RIZZDB_ASSETS_DIR"),
            "expected actionable fallback message on {ui_path}, got: {body}"
        );
    }

    let (st, health) = http_json(&mut reader, &mut writer, "GET", "/api/health", None);
    assert_eq!(st, 200);
    assert_eq!(health["ok"], true);

    drop(reader);
    drop(writer);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}
