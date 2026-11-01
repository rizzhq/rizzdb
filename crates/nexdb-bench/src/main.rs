//! `nexdb-experiment`: runs the Phase 7 experiments (see `--help`).

#![allow(clippy::print_stdout)]

use std::sync::Arc;
use std::time::Instant;

use nexdb_bench::data::{Zipf, items_table, load};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .map_or(1_000_000, |a| a.parse().expect("rows"));
    let engine = Engine::create(Arc::new(SimVfs::new(1)), EngineConfig::default()).expect("create");
    engine.create_table(items_table()).expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let t = Instant::now();
    load(&engine, &mut rng, &Zipf::default(), n, 1_000).expect("load");
    println!("loaded {n} rows in {:?}", t.elapsed());
    let t = Instant::now();
    let rows = engine
        .begin()
        .scan(nexdb_bench::data::ITEMS)
        .expect("scan")
        .len();
    println!("row scan {rows} rows in {:?}", t.elapsed());
}
