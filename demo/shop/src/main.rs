//! CLI entry point for `rizzdb-demo-shop` (stateless `pgwire` web server + `--seed-only` seeder).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rizzdb_demo_shop::pg_pool::PgConfig;
use rizzdb_demo_shop::pg_shop::{PgDemoHttpServer, PgShopApp, default_assets_dir, record_open_ms};
use rizzdb_demo_shop::seed::{Scale, open_or_create, open_or_create_with_workers, seed_database};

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
    let mut readonly_database_url = std::env::var("READONLY_DATABASE_URL")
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
            "--readonly-database-url" => {
                readonly_database_url = Some(args.next().expect("missing --readonly-database-url"))
            }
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
                    "Usage:\n  rizzdb-demo-shop --database-url postgres://... [--readonly-database-url postgres://...] [--addr 0.0.0.0:8080] [--metrics-url http://...:9100/metrics] [--assets-dir DIR]\n  rizzdb-demo-shop --seed-only [--dir DIR] [--scale tiny|small|medium|large|xl|1m|xxl|2.5m|10m] [--workers N]"
                );
                return;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }

    if seed_only {
        std::fs::create_dir_all(&dir).expect("create --dir");
        let t0 = Instant::now();
        let open = |p: &std::path::Path| match workers {
            Some(w) => open_or_create_with_workers(p, w),
            None => open_or_create(p),
        };
        let db = open(&dir).expect("open_or_create");
        let summary = seed_database(&db, scale).expect("seed_database");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        record_open_ms(elapsed_ms);
        match &summary {
            Some(s) => println!(
                "rizzdb-demo-shop DB seeded ({elapsed_ms:.1} ms): categories={} products={} users={} orders={} order_items={}",
                s.categories, s.products, s.users, s.orders, s.order_items
            ),
            None => println!("rizzdb-demo-shop DB ready ({elapsed_ms:.1} ms)"),
        }
        db.close().expect("db.close");
        // Reopen once so the new manifest deletes compacted runs before packaging the directory.
        let db = open(&dir).expect("reopen");
        db.close().expect("db.close");
        return;
    }

    let url = database_url.unwrap_or_else(|| {
        eprintln!(
            "error: missing --database-url / DATABASE_URL (pass --seed-only to seed a data directory)"
        );
        std::process::exit(2);
    });
    let t0 = Instant::now();
    let cfg = PgConfig::parse_url(&url).expect("invalid --database-url / DATABASE_URL");
    let ro_cfg = match readonly_database_url {
        Some(ro_url) => Some(
            PgConfig::parse_url(&ro_url)
                .expect("invalid --readonly-database-url / READONLY_DATABASE_URL"),
        ),
        None => {
            eprintln!(
                "warning: READONLY_DATABASE_URL / --readonly-database-url not set; falling back to startup default_transaction_read_only=on for /api/sql (configure rizzdb-server --readonly-user in production)"
            );
            None
        }
    };
    let app = Arc::new(PgShopApp::new_lazy_with_readonly(cfg, ro_cfg, metrics_url));
    let srv = PgDemoHttpServer::bind_with_assets(&addr, Arc::clone(&app), assets_dir)
        .expect("PgDemoHttpServer::bind_with_assets");
    record_open_ms(t0.elapsed().as_secs_f64() * 1_000.0);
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
                        println!("rizzdb-demo-shop (pgwire) ready after {attempt} probe(s)");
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
