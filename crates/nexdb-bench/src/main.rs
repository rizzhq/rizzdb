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
        #[allow(clippy::cast_precision_loss)]
        commit_rate: Some(arg("--commit-rate", 2_000) as f64).filter(|r| *r > 0.0),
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

fn crash() {
    let rows = i64::try_from(arg("--rows", 20_000)).expect("rows");
    let iterations = usize::try_from(arg("--iterations", 20)).expect("iterations");
    let t = Instant::now();
    let stats = nexdb_bench::crash::crash_loop(rows, iterations, arg("--seed", 1));
    println!("crash loop ({rows} rows) in {:?}: {stats:#?}", t.elapsed());
}

fn recovery() {
    let rows = i64::try_from(arg("--rows", 1_000_000)).expect("rows");
    let times = nexdb_bench::crash::recovery_times(rows, 10_000, arg("--seed", 1));
    println!("{times:#?}");
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("correctness") => correctness(),
        Some("crash") => crash(),
        Some("recovery") => recovery(),
        _ => {
            eprintln!(
                "usage: nexdb-experiment correctness|crash|recovery [--rows N] [--seconds S] [--iterations K] [--commit-rate R] [--seed X]"
            );
            std::process::exit(2);
        }
    }
}
