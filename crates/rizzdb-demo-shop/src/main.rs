//! CLI entry point for `rizzdb-demo-shop` (seeder + Cloud Run / local HTTP server).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rizzdb_demo_shop::http::{DemoHttpServer, default_assets_dir, record_open_ms};
use rizzdb_demo_shop::seed::{Scale, open_or_create, open_or_create_with_workers, seed_database};
use rizzdb_demo_shop::shop::ShopApp;

#[allow(clippy::disallowed_methods)] // standalone CLI binary outside deterministic simulation
fn main() {
    let default_port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_owned());
    let mut addr = format!("0.0.0.0:{default_port}");
    let mut dir = PathBuf::from(
        std::env::var("RIZZDB_DEMO_DIR").unwrap_or_else(|_| "rizzdb-demo-shop.db".to_owned()),
    );
    let mut database_url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut metrics_url = std::env::var("RIZZDB_METRICS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut assets_dir = default_assets_dir();
    let mut scale = Scale::Medium;
    let mut seed_only = false;
    let mut workers: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => addr = args.next().expect("missing --addr value"),
            "--dir" => dir = PathBuf::from(args.next().expect("missing --dir value")),
            "--database-url" => database_url = Some(args.next().expect("missing --database-url")),
            "--metrics-url" => metrics_url = Some(args.next().expect("missing --metrics-url")),
            "--assets-dir" => {
                assets_dir = PathBuf::from(args.next().expect("missing --assets-dir value"));
            }
            "--scale" => {
                let s = args.next().expect("missing --scale value");
                scale = Scale::parse(&s)
                    .expect("invalid --scale (expected small|medium|large|xl|1m|xxl|2.5m|10m)");
            }
            "--workers" => {
                let raw = args.next().expect("missing --workers value");
                workers = Some(raw.parse::<usize>().expect("invalid --workers integer"));
            }
            "--seed-only" => seed_only = true,
            "-h" | "--help" => {
                println!(
                    "Usage: rizzdb-demo-shop [--addr 0.0.0.0:8080] [--database-url postgres://...] [--metrics-url http://...:9100/metrics] [--dir DIR] [--assets-dir DIR] [--scale small|medium|large|xl|1m|xxl|2.5m|10m] [--workers N] [--seed-only]"
                );
                return;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }

    if !seed_only && let Some(url) = database_url {
        let cfg = rizzdb_demo_shop::pg_pool::PgConfig::parse_url(&url)
            .expect("invalid --database-url / DATABASE_URL");
        let app = Arc::new(rizzdb_demo_shop::pg_shop::PgShopApp::new_lazy(
            cfg,
            metrics_url,
        ));
        let srv = rizzdb_demo_shop::pg_shop::PgDemoHttpServer::bind_with_assets(
            &addr,
            Arc::clone(&app),
            assets_dir,
        )
        .expect("PgDemoHttpServer::bind_with_assets");
        println!(
            "rizzdb-demo-shop (pgwire) listening on http://{}",
            srv.local_addr()
        );
        let warmup_app = Arc::clone(&app);
        let _ = std::thread::Builder::new()
            .name("pgwire-warmup".to_owned())
            .spawn(move || {
                let mut backoff = std::time::Duration::from_millis(100);
                let max_backoff = std::time::Duration::from_secs(2);
                let mut attempt = 0u64;
                loop {
                    attempt += 1;
                    match warmup_app.ensure_ready() {
                        Ok(()) => {
                            println!(
                                "rizzdb-demo-shop (pgwire) ready after {attempt} probe(s)"
                            );
                            return;
                        }
                        Err(e) => {
                            if attempt == 1 || attempt.is_multiple_of(10) {
                                eprintln!(
                                    "rizzdb-demo-shop (pgwire) waiting for rizzdb-server (attempt {attempt}): {e}"
                                );
                            }
                            std::thread::sleep(backoff);
                            backoff = (backoff * 2).min(max_backoff);
                        }
                    }
                }
            });
        loop {
            std::thread::park();
        }
    }

    std::fs::create_dir_all(&dir).expect("create --dir");
    let t0 = Instant::now();
    // The index files the open reads whole, read ahead in parallel with it (`prefetch`).
    let _prefetch = rizzdb_demo_shop::prefetch::start(&dir);
    let open = |p: &std::path::Path| match workers {
        Some(w) => open_or_create_with_workers(p, w),
        None => open_or_create(p),
    };
    let (db, events) = open(&dir).expect("open_or_create");
    let summary = seed_database(&db, &events, scale).expect("seed_database");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    record_open_ms(elapsed_ms);
    match &summary {
        Some(s) => println!(
            "rizzdb-demo-shop DB seeded ({elapsed_ms:.1} ms): categories={} products={} users={} orders={} order_items={} event_marks={}",
            s.categories, s.products, s.users, s.orders, s.order_items, s.event_marks
        ),
        None => println!("rizzdb-demo-shop DB ready ({elapsed_ms:.1} ms)"),
    }

    if seed_only {
        drop(events);
        db.close().expect("db.close");
        // Reopened once: the open's new manifest lets the runs the seed's compaction replaced
        // be deleted, so the image holds none (every instance would delete them at its open).
        let (db, events) = open(&dir).expect("reopen");
        drop(events);
        db.close().expect("db.close");
        return;
    }

    let otel_cfg = rizzdb_otel::OtelConfig {
        data_dir: Some(dir),
        open_ms: Some(elapsed_ms),
        ..rizzdb_otel::OtelConfig::default()
    };
    let app = Arc::new(
        ShopApp::new_with_otel_config(db, events, otel_cfg).expect("ShopApp::new_with_otel_config"),
    );
    let srv = DemoHttpServer::bind_with_assets(&addr, Arc::clone(&app), assets_dir)
        .expect("DemoHttpServer::bind_with_assets");
    println!("rizzdb-demo-shop listening on http://{}", srv.local_addr());

    // Stay alive indefinitely (Cloud Run sends SIGTERM on scale-to-zero).
    loop {
        std::thread::park();
    }
}
