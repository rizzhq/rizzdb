//! `nexdb-experiment <run> [options]`: the Phase 7 runs (Phase 7 spec, "Runs").
//!
//! Runs: `correctness --rows N --seconds S`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_bench::shadow::verify;
use nexdb_bench::workload::{WorkloadConfig, engine_config, run, setup};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, ThreadExecutor};

fn arg(name: &str, default: u64) -> u64 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map_or(default, |v| v.parse().expect("number"))
}

fn correctness() {
    let rows = i64::try_from(arg("--rows", 1_000_000)).expect("rows");
    let seconds = arg("--seconds", 3_600);
    let executor = ThreadExecutor::new();
    let engine = Engine::create(
        Arc::new(SimVfs::new(arg("--seed", 1))),
        engine_config(Some(executor.clone())),
    )
    .expect("create");
    let t = Instant::now();
    let mut commits = setup(&engine, rows, arg("--seed", 1));
    println!(
        "setup: {rows} rows loaded and representations built in {:?}",
        t.elapsed()
    );
    let cfg = WorkloadConfig {
        duration: Duration::from_secs(seconds),
        seed: arg("--seed", 1),
        ..WorkloadConfig::default()
    };
    let report = run(&engine, rows, &cfg);
    println!("run: {:?}\n{:#?}", report.elapsed, report.counters);
    commits.extend(report.commits);
    let t = Instant::now();
    match verify(commits, report.observations) {
        Ok(n) => println!(
            "shadow oracle: {n} observations checked, 0 divergences ({:?})",
            t.elapsed()
        ),
        Err(e) => {
            eprintln!("shadow oracle: {e}");
            std::process::exit(1);
        }
    }
    println!("index stats: {:#?}", engine.index_stats());
    println!("projection stats: {:#?}", engine.projection_stats());
    drop(engine);
    assert!(
        executor.panics().is_empty(),
        "maintenance panicked: {:?}",
        executor.panics()
    );
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("correctness") => correctness(),
        _ => {
            eprintln!("usage: nexdb-experiment correctness [--rows N] [--seconds S] [--seed X]");
            std::process::exit(2);
        }
    }
}
