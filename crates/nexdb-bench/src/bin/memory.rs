//! `nexdb-memory [--rows N]`: V4 (Phase 7 spec, "Memory (V4)"). Live heap bytes from a counting
//! global allocator, minus the simulated file system's bytes, after each stage.

#![allow(clippy::print_stdout)]

use std::alloc::System;
use std::sync::Arc;
use std::time::Duration;

use nexdb_bench::data::{ITEMS, Zipf, items_table, load};
use nexdb_bench::workload::{INDEX, PROJECTION, engine_config};
use nexdb_core::ColumnId;
use nexdb_log::SimVfs;
use nexdb_txn::Engine;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn live() -> i128 {
    let s = GLOBAL.stats();
    // `bytes_allocated`/`bytes_deallocated` already include reallocation growth and shrinkage.
    i128::try_from(s.bytes_allocated).expect("fits")
        - i128::try_from(s.bytes_deallocated).expect("fits")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rows: i64 = args
        .iter()
        .position(|a| a == "--rows")
        .and_then(|i| args.get(i + 1))
        .map_or(1_000_000, |v| v.parse().expect("rows"));
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs.clone(), engine_config(None)).expect("create");
    engine.create_table(items_table()).expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    let debug = std::env::var("NEXDB_MEMORY_DEBUG").is_ok();
    if debug {
        println!(
            "after load: live {} vfs {}",
            live() - base,
            vfs.resident_bytes()
        );
    }
    engine.checkpoint().expect("checkpoint"); // drops the loaded WAL from the file system
    engine.gc();
    if debug {
        println!(
            "after checkpoint+gc: live {} vfs {} objects {}",
            live() - base,
            vfs.resident_bytes(),
            vfs.file_objects()
        );
    }
    #[allow(clippy::cast_possible_wrap)]
    let heap = |vfs: &SimVfs| live() - base - vfs.resident_bytes() as i128;
    let row_store = heap(&vfs);
    let wait = Duration::from_secs(600);
    engine
        .create_projection(
            "items_p",
            ITEMS,
            vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
        )
        .expect("projection");
    assert!(engine.wait_for_coverage(PROJECTION, engine.visible_ts(), wait));
    let before = engine
        .projection_stats()
        .compactions
        .load(std::sync::atomic::Ordering::Relaxed);
    engine.compact(PROJECTION);
    while engine
        .projection_stats()
        .compactions
        .load(std::sync::atomic::Ordering::Relaxed)
        == before
    {
        engine.maintain();
    }
    engine.gc();
    let with_projection = heap(&vfs);
    engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("index");
    assert!(engine.wait_for_index(INDEX, engine.visible_ts(), wait));
    engine.gc();
    let with_index = heap(&vfs);
    let per_row = |b: i128| b / i128::from(rows);
    println!("V4 rows {rows}");
    println!(
        "  row store (incl. durable state): {row_store} B ({} B/row)",
        per_row(row_store)
    );
    println!(
        "  projection: {} B ({} B/row)",
        with_projection - row_store,
        per_row(with_projection - row_store)
    );
    println!(
        "  index: {} B ({} B/row)",
        with_index - with_projection,
        per_row(with_index - with_projection)
    );
    println!("  simulated file system: {} B", vfs.resident_bytes());
    #[allow(clippy::cast_precision_loss)]
    let ratio = with_index as f64 / row_store as f64;
    println!(
        "  total / row store = {ratio:.3} (V4 confirmed if <= 2.0: {})",
        ratio <= 2.0
    );
}
