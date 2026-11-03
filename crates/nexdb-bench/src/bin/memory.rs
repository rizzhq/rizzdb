//! `nexdb-memory [--rows N]`: V4 (Phase 7 spec, "Memory (V4)"). Live heap bytes from a counting
//! global allocator, minus the simulated file system's bytes, after each stage.
//!
//! `nexdb-memory larger-than-memory --dir D [--budget-mib 64] [--data-mib 256] [--seconds 300]
//! [--commit-rate R] [--seed X]`: the Phase 13b 4× memory run ([`nexdb_bench::ltm`]).
//!
//! `nexdb-memory oversized-reopen --dir D [--written-budget-mib 1024] [--budget-mib 64]
//! [--wal-mib 128]`: the replay heap peak of a reopen with segments above the budget's cap.
//!
//! `nexdb-memory --workload S [--rows N]`: runs the correctness workload for `S` seconds and
//! samples live heap, simulated file system bytes and the projection delta every 30 s, to tell
//! heap growth from allocator fragmentation in long runs.

#![allow(clippy::print_stdout)]
// The harness drives its own threads (as the library does); the engine runs on its Executor.
#![allow(clippy::disallowed_methods)]

use std::alloc::System;
use std::sync::Arc;
use std::time::Duration;

use nexdb_bench::data::{ITEMS, Zipf, items_table, load};
use nexdb_bench::workload::{INDEX, PROJECTION, WorkloadConfig, engine_config, setup};
use nexdb_core::ColumnId;
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, ThreadExecutor};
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

fn workload(rows: i64, seconds: u64) {
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let executor = ThreadExecutor::new();
    let engine =
        Engine::create(vfs.clone(), engine_config(Some(executor.clone()))).expect("create");
    let commits = setup(&engine, rows, 1);
    let cfg = WorkloadConfig {
        duration: Duration::from_secs(seconds),
        commit_rate: Some(2_000.0),
        ..WorkloadConfig::default()
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let start = std::time::Instant::now();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                println!(
                    "t={}s live={} MiB vfs={} MiB delta_rows={:?}",
                    start.elapsed().as_secs(),
                    (live() - base) >> 20,
                    vfs.resident_bytes() >> 20,
                    engine.projection_delta_len(PROJECTION)
                );
                for _ in 0..30 {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let report = nexdb_bench::workload::run(&engine, rows, &cfg, commits);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        sampler.join().expect("sampler");
        println!(
            "checked {} divergence {:?}",
            report.checked, report.divergence
        );
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
    };
    let rows: i64 = flag("--rows").map_or(1_000_000, |v| v.parse().expect("rows"));
    if args.get(1).map(String::as_str) == Some("larger-than-memory") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let budget = mib("--budget-mib", 64);
        let opts = nexdb_bench::ltm::LtmOptions {
            dir: flag("--dir").expect("--dir <empty directory>").into(),
            budget,
            data: flag("--data-mib").map_or(4 * budget, |v| v.parse::<u64>().expect("MiB") << 20),
            workload: Duration::from_secs(flag("--seconds").map_or(300, |v| v.parse().expect("s"))),
            commit_rate: flag("--commit-rate").map_or(2_000.0, |v| v.parse().expect("rate")),
            seed: flag("--seed").map_or(1, |v| v.parse().expect("seed")),
        };
        let report = nexdb_bench::ltm::larger_than_memory(&opts, &live);
        println!("larger-than-memory {opts:?}: {report:#?}");
        let ok = report.heap_violations.0 == 0 && report.metadata_max.1 <= report.metadata_max.0;
        println!(
            "verdict: {}",
            if ok {
                "within bounds"
            } else {
                "BOUND EXCEEDED"
            }
        );
        return;
    }
    if args.get(1).map(String::as_str) == Some("oversized-reopen") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let dir: std::path::PathBuf = flag("--dir").expect("--dir <empty directory>").into();
        let report = nexdb_bench::ltm::oversized_reopen(
            &dir,
            mib("--written-budget-mib", 1_024),
            mib("--budget-mib", 64),
            mib("--wal-mib", 128),
            &live,
        );
        println!("oversized reopen: {report:#?}");
        return;
    }
    if let Some(seconds) = flag("--workload") {
        workload(rows, seconds.parse().expect("seconds"));
        return;
    }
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
    engine.checkpoint_flushing().expect("checkpoint"); // drops the loaded WAL from the file system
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
    let heap = |vfs: &SimVfs| live() - base - vfs.heap_bytes() as i128;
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
        "  row store (authorities and durable meta state): {row_store} B ({} B/row)",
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
    println!(
        "  simulated file system: {} B ({} B heap incl. slack, subtracted)",
        vfs.resident_bytes(),
        vfs.heap_bytes()
    );
    #[allow(clippy::cast_precision_loss)]
    let ratio = with_index as f64 / row_store as f64;
    println!(
        "  total / row store = {ratio:.3} (V4 confirmed if <= 2.0: {})",
        ratio <= 2.0
    );
}
