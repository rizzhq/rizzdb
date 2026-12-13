//! End-to-end HTTP integration tests for the Demo E-shop (disjunctive faceting, typeahead,
//! checkout, analytics, and SQL playground).
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use rizzdb_demo_shop::http::DemoHttpServer;
use rizzdb_demo_shop::seed::{Scale, ensure_schema, seed_database};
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

    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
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
    assert_eq!(v["stats"]["products"], Scale::Tiny.counts().0);
    assert_eq!(v["stats"]["orders"], Scale::Tiny.counts().2);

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
    let (sibling_brand, cnt_sibling) = brands1
        .iter()
        .filter_map(|b| {
            let name = b["value"].as_str()?;
            let cnt = b["count"].as_u64()?;
            (name != "NordTech" && cnt > 0).then_some((name.to_owned(), cnt))
        })
        .next()
        .expect("disjunctive brand facet must retain non-zero sibling counts");
    assert_eq!(cnt_nord, v1["total"].as_u64().unwrap());

    //    (b) Selecting brand=NordTech,<sibling> unions them (OR within facet) so total == cnt_nord + cnt_sibling!
    let (st, v2) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products?category=1&brand=NordTech,{sibling_brand}&limit=50"),
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(v2["facet_path"], "Bitmap");
    assert_eq!(v2["total"].as_u64().unwrap(), cnt_nord + cnt_sibling);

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
    // Disjunctive check on s2: unselected sibling RAM values (e.g. "8 GB" / "16 GB" / "128 GB")
    // must still have non-zero counts even though 32 GB & 64 GB are selected!
    let s2_counts = v3["facets"]["text"]["s2"].as_array().unwrap();
    let sibling_total: u64 = s2_counts
        .iter()
        .filter(|x| !matches!(x["value"].as_str(), Some("32 GB" | "64 GB")))
        .filter_map(|x| x["count"].as_u64())
        .sum();
    assert!(
        sibling_total > 0,
        "disjunctive s2 facet must still count sibling RAM values: {s2_counts:?}"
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
    // The full-text match restricts the bitmap facet request itself.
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
    // ("laptop" is in no product name; plurals are stemmed).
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
    let (st, cat8_sample) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?category=8&limit=1",
        None,
    );
    assert_eq!(st, 200);
    let cat8_brand = cat8_sample["items"][0]["brand"]
        .as_str()
        .expect("category 8 must have at least one seeded product")
        .to_owned();
    let (st, sug_scoped) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!(
            "/api/suggest?q={}&category=8",
            cat8_brand.to_ascii_lowercase()
        ),
        None,
    );
    assert_eq!(st, 200);
    let scoped_products = sug_scoped["products"].as_array().unwrap();
    assert!(
        !scoped_products.is_empty(),
        "category-scoped typeahead must find matching {cat8_brand} products in category 8"
    );
    assert!(
        scoped_products
            .iter()
            .all(|p| p["category_id"] == 8 && p["brand"] == cat8_brand)
    );

    // "Featured" lists in-stock products first, then sold-out ones, each part by rating DESC,
    // id DESC, walked end-to-end with keyset cursors (zero OFFSET, no ?page=).
    let (st, first) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products?limit=50",
        None,
    );
    assert_eq!(st, 200);
    assert!(
        first.get("page").is_none(),
        "page field must be removed: {first}"
    );
    let total_all = first["total"].as_u64().unwrap();
    let in_stock_total = first["facets"]["in_stock"]["true"].as_u64().unwrap();
    let sold_out_total = first["facets"]["in_stock"]["false"].as_u64().unwrap();
    assert!(
        in_stock_total > 0 && sold_out_total > 0,
        "the seed has both"
    );
    assert_eq!(first["has_prev"], false);
    assert_eq!(first["has_more"], true);
    assert!(first["next_cursor"].as_str().is_some());

    // Walk every page via `after=next_cursor`, verifying the exact in-stock -> sold-out boundary
    // and round-trip `before=prev_cursor` across the boundary page.
    let mut all_featured: Vec<serde_json::Value> = Vec::new();
    let mut cur_resp = first;
    let mut boundary_prev_cursor: Option<String> = None;
    let mut page_before_boundary_ids: Vec<i64> = Vec::new();
    loop {
        let items = cur_resp["items"].as_array().unwrap();
        let prev_len = all_featured.len() as u64;
        if prev_len < in_stock_total && prev_len + items.len() as u64 > in_stock_total {
            boundary_prev_cursor = cur_resp["prev_cursor"].as_str().map(str::to_owned);
        }
        if prev_len + items.len() as u64 <= in_stock_total {
            page_before_boundary_ids = items.iter().map(|p| p["id"].as_i64().unwrap()).collect();
        }
        all_featured.extend(items.iter().cloned());
        if cur_resp["has_more"].as_bool() != Some(true) {
            assert!(cur_resp["next_cursor"].is_null());
            break;
        }
        let next = cur_resp["next_cursor"].as_str().unwrap().to_owned();
        let (st, next_resp) = http_json(
            &mut reader,
            &mut writer,
            "GET",
            &format!("/api/products?limit=50&after={next}"),
            None,
        );
        assert_eq!(st, 200);
        cur_resp = next_resp;
    }
    assert_eq!(all_featured.len() as u64, total_all);
    let in_stock_n = usize::try_from(in_stock_total).unwrap();
    assert!(
        all_featured[..in_stock_n]
            .iter()
            .all(|p| p["in_stock"] == true)
    );
    assert!(
        all_featured[in_stock_n..]
            .iter()
            .all(|p| p["in_stock"] == false)
    );
    for part in [&all_featured[..in_stock_n], &all_featured[in_stock_n..]] {
        let keys: Vec<(i64, i64)> = part
            .iter()
            .map(|p| {
                (
                    p["rating_tenths"].as_i64().unwrap(),
                    p["id"].as_i64().unwrap(),
                )
            })
            .collect();
        assert!(
            keys.windows(2).all(|w| w[0] > w[1]),
            "featured order violated"
        );
    }
    if let Some(prev_cur) = boundary_prev_cursor {
        let (st, back) = http_json(
            &mut reader,
            &mut writer,
            "GET",
            &format!("/api/products?limit=50&before={prev_cur}"),
            None,
        );
        assert_eq!(st, 200);
        let back_ids: Vec<i64> = back["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_i64().unwrap())
            .collect();
        assert_eq!(back_ids, page_before_boundary_ids);
    }

    drop(reader);
    drop(writer);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}

#[test]
fn demo_shop_keyset_sorts_reviews_checkout_analytics_and_sql() {
    let (db, events) = crate::open_in_memory();
    seed_database(&db, &events, Scale::Tiny).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv = DemoHttpServer::bind("127.0.0.1:0", Arc::clone(&app)).unwrap();

    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // Forward + backward keyset round-trip across SQL sorts, JSON spec filters, FTS BM25, and
    // FTS explicit sort.
    for query in [
        "/api/products?category=1&sort=price&limit=7",
        "/api/products?category=1&sort=-price&limit=7",
        "/api/products?category=1&sort=rating&limit=7",
        "/api/products?category=1&sort=id&limit=7",
        "/api/products?category=1&s2=32+GB,64+GB&sort=price&limit=4",
        "/api/products?category=1&s2=32+GB,64+GB&sort=featured&limit=4",
        "/api/products?q=pro&limit=5",
        "/api/products?q=pro&sort=price&limit=5",
        "/api/products?q=pro&sort=id&limit=5",
    ] {
        let (st, p1) = http_json(&mut reader, &mut writer, "GET", query, None);
        assert_eq!(st, 200, "query={query}");
        let p1_ids: Vec<i64> = p1["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_i64().unwrap())
            .collect();
        assert!(!p1_ids.is_empty(), "query={query}");
        if p1["has_more"].as_bool() == Some(true) {
            let next = p1["next_cursor"].as_str().unwrap();
            let (st, p2) = http_json(
                &mut reader,
                &mut writer,
                "GET",
                &format!("{query}&after={next}"),
                None,
            );
            assert_eq!(st, 200, "p2 query={query}");
            let p2_ids: Vec<i64> = p2["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_i64().unwrap())
                .collect();
            assert!(!p2_ids.is_empty(), "p2 empty for {query}");
            assert!(
                p1_ids.iter().all(|id| !p2_ids.contains(id)),
                "pages must not overlap for {query}: {p1_ids:?} vs {p2_ids:?}"
            );
            assert_eq!(p2["has_prev"], true, "p2 has_prev for {query}");
            let prev = p2["prev_cursor"].as_str().unwrap();
            let (st, back) = http_json(
                &mut reader,
                &mut writer,
                "GET",
                &format!("{query}&before={prev}"),
                None,
            );
            assert_eq!(st, 200, "back query={query}");
            let back_ids: Vec<i64> = back["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_i64().unwrap())
                .collect();
            assert_eq!(back_ids, p1_ids, "before round-trip for {query}");
        }
    }

    // Product reviews cursor pagination (submit 3 reviews on product 1 and walk with limit=2).
    for i in 0..3 {
        let (st, _) = http_json(
            &mut reader,
            &mut writer,
            "POST",
            "/api/products/1/reviews",
            Some(&serde_json::json!({
                "user_id": 42,
                "rating": 5 - (i % 2),
                "title": format!("Cursor review {i}"),
                "body": "Great product performance."
            })),
        );
        assert_eq!(st, 201);
    }
    let (st, rv1) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        "/api/products/1/reviews?limit=2",
        None,
    );
    assert_eq!(st, 200);
    assert!(rv1["total"].as_u64().unwrap() >= 3);
    assert_eq!(rv1["count"], rv1["total"]);
    assert_eq!(rv1["has_more"], true);
    let rv_next = rv1["next_cursor"].as_str().unwrap();
    let (st, rv2) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products/1/reviews?limit=2&after={rv_next}"),
        None,
    );
    assert_eq!(st, 200);
    let rv1_ids: Vec<i64> = rv1["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    let rv2_ids: Vec<i64> = rv2["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert!(!rv2_ids.is_empty());
    assert!(rv1_ids.iter().all(|id| !rv2_ids.contains(id)));
    let rv_prev = rv2["prev_cursor"].as_str().unwrap();
    let (st, rv_back) = http_json(
        &mut reader,
        &mut writer,
        "GET",
        &format!("/api/products/1/reviews?limit=2&before={rv_prev}"),
        None,
    );
    assert_eq!(st, 200);
    let rv_back_ids: Vec<i64> = rv_back["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(rv_back_ids, rv1_ids);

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
    assert!(new_order_id > Scale::Tiny.counts().2 as i64);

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
    let (db, events) = crate::open_in_memory();
    ensure_schema(&db).unwrap();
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
    let (db, events) = crate::open_in_memory();
    ensure_schema(&db).unwrap();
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

#[test]
fn http_hardening_short_paths_retention_auth_and_otlp_caps() {
    let dir = tempfile::tempdir().unwrap();
    let (db, events) = crate::open_in_memory();
    ensure_schema(&db).unwrap();
    let app = Arc::new(ShopApp::new(db, events).unwrap());
    let srv =
        DemoHttpServer::bind_with_assets("127.0.0.1:0", Arc::clone(&app), dir.path().to_path_buf())
            .unwrap();

    let stream = TcpStream::connect(srv.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // Malformed short paths must never slice-panic.
    for (method, path) in [
        ("GET", "/api/products/reviews"),
        ("POST", "/api/products/reviews"),
        ("POST", "/api/orders/cancel"),
        ("POST", "/api/orders/transition"),
        ("POST", "/api/shipments/status"),
        ("POST", "/api/reviews/moderate"),
    ] {
        let (st, _) = http_raw(&mut reader, &mut writer, method, path, None);
        assert!(
            st == 400 || st == 404,
            "expected 400/404 for {method} {path}, got {st}"
        );
    }

    // Public demo must reject unauthenticated retention purge.
    let (st, _) = http_raw(
        &mut reader,
        &mut writer,
        "POST",
        "/api/otel/retention",
        Some(&json!({"before_ns": 1})),
    );
    assert_eq!(st, 403);

    // Oversized OTLP ingest (> 128 KiB) must be rejected with 413.
    let big_payload = "x".repeat(130 * 1024);
    let raw_req = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
        big_payload.len(),
        big_payload
    );
    writer.write_all(raw_req.as_bytes()).unwrap();
    writer.flush().unwrap();
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let st: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(st, 413);

    drop(reader);
    drop(writer);
    srv.shutdown();
    Arc::try_unwrap(app).ok().unwrap().close().unwrap();
}
