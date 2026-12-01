//! CLI entry point for `rizzdb-demo-shop` (seeder + web server).

use std::path::PathBuf;
use std::time::Instant;

use rizzdb_demo_shop::seed::{Scale, open_or_create, seed_database};

#[allow(clippy::disallowed_methods)] // standalone CLI binary outside deterministic simulation
fn main() {
    let mut dir = PathBuf::from("rizzdb-demo-shop.db");
    let mut scale = Scale::Medium;
    let mut seed_only = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => dir = PathBuf::from(args.next().expect("missing --dir value")),
            "--scale" => {
                let s = args.next().expect("missing --scale value");
                scale = Scale::parse(&s).expect("invalid --scale (expected small|medium|large)");
            }
            "--seed-only" => seed_only = true,
            "-h" | "--help" => {
                println!(
                    "Usage: rizzdb-demo-shop [--dir DIR] [--scale small|medium|large] [--seed-only]"
                );
                return;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }

    std::fs::create_dir_all(&dir).expect("create --dir");
    let t0 = Instant::now();
    let (db, events) = open_or_create(&dir).expect("open_or_create");
    let summary = seed_database(&db, &events, scale).expect("seed_database");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "rizzdb-demo-shop ready ({elapsed_ms:.1} ms): categories={} products={} users={} orders={} order_items={} event_marks={}",
        summary.categories,
        summary.products,
        summary.users,
        summary.orders,
        summary.order_items,
        summary.event_marks
    );

    if seed_only {
        drop(events);
        db.close().expect("db.close");
    }
}
