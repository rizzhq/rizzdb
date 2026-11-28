//! Phase 7 exit criterion 2 at CI scale: the workload with cross-path checks, verified by the
//! shadow oracle.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use nexdb_bench::workload::{Counters, WorkloadConfig, engine_config, run, setup};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, ThreadExecutor};

/// The coverage a run must reach. The run lasts until it does (capped), because how much a
/// 3 s debug run gets done depends on the machine and on the tests running beside it. A
/// checkpoint follows 500 commits (`checkpoint_after_commits`), so `checkpoints >= 1` also
/// bounds the commits.
fn covered(c: &Counters) -> bool {
    c.observations.load(Relaxed) >= 150
        && c.columns_answered.load(Relaxed) >= 10
        && c.index_answered.load(Relaxed) >= 10
        && c.historical.load(Relaxed) >= 10
        && c.checkpoints.load(Relaxed) >= 1
        && c.rebuilds_requested.load(Relaxed) >= 2
        && c.oracle_rounds.load(Relaxed) >= 5
}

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
        until: Some(covered),
        max_duration: std::time::Duration::from_secs(60),
        // Phase 30a item 24: counted triggers. A rebuild every second of wall time let a loaded
        // host rebuild the index before it answered ten reads; now a rebuild follows four
        // answered index reads, and a checkpoint every 500 commits.
        rebuild_every: None,
        rebuild_after_index_reads: Some(4),
        checkpoint_every: None,
        checkpoint_after_commits: Some(500),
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
    assert!(covered(c), "coverage reached within {:?}", report.elapsed);
    assert_eq!(
        checked,
        c.observations.load(Relaxed),
        "the oracle checked every observation"
    );
    assert!(report.memory.len() >= 5, "streaming oracle rounds ran");
}
