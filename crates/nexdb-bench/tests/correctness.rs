//! Phase 7 exit criterion 2 at CI scale: the workload with cross-path checks, verified by the
//! shadow oracle.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use nexdb_bench::workload::{WorkloadConfig, engine_config, run, setup};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, ThreadExecutor};

#[test]
fn workload_matches_the_shadow_oracle() {
    let executor = ThreadExecutor::new();
    let engine = Engine::create(
        Arc::new(SimVfs::new(7)),
        engine_config(Some(executor.clone())),
    )
    .unwrap();
    let commits = setup(&engine, 20_000, 7);
    let cfg = WorkloadConfig {
        duration: std::time::Duration::from_secs(3),
        compact_every: Some(std::time::Duration::from_millis(500)),
        rebuild_every: Some(std::time::Duration::from_millis(1_000)),
        checkpoint_every: Some(std::time::Duration::from_millis(1_000)),
        oracle_every: std::time::Duration::from_millis(300),
        ..WorkloadConfig::default()
    };
    let report = run(&engine, 20_000, &cfg, commits);
    let c = &report.counters;
    eprintln!("{c:#?}");
    assert_eq!(report.divergence, None);
    let checked = report.checked;
    eprintln!("checked {checked} observations");
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    assert!(c.commits.load(Relaxed) >= 100);
    assert!(checked >= 150, "observations checked in a 3 s debug run");
    assert!(report.memory.len() >= 5, "streaming oracle rounds ran");
    assert!(c.column_answered.load(Relaxed) >= 10);
    assert!(c.index_answered.load(Relaxed) >= 10);
    assert!(c.historical.load(Relaxed) >= 10);
    assert!(c.checkpoints.load(Relaxed) >= 1);
}
