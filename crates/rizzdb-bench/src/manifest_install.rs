//! `rizzdb-experiment manifest-install` (Phase 26 item 26a/0, exit 1): the time of one LSM
//! flush's manifest install with few and with many runs in other tables. Before the edit log
//! (ADR 0036) an install lists the directory and writes the whole manifest, so its time grows
//! with every run the database holds; exit 1 asks for the median with 2 000 runs in other tables
//! to be at most 2 × the median with 10.
//!
//! Each case is a fresh engine on `SimVfs` without an executor (nothing compacts on its own):
//! the other runs are made by one-row flushes of `max(1, runs / 20)` other LSM tables, ten or
//! fewer per tree, so no tree reaches `l0_stop`. Then a target table flushes one row `installs`
//! times; the `lsm_flush` call (the one-row run's write and its install) is timed. Every eighth
//! flush the target's level 0 is drained untimed, so the target never stalls.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, RowStorage};

use crate::data::{Zipf, gen_row, items_table};
use crate::workload::engine_config;

/// One case of [`manifest_install`].
#[derive(Clone, Debug, Default)]
pub struct InstallCase {
    /// Runs the other tables' published roots name (both trees).
    pub other_runs: usize,
    /// Timed flush installs.
    pub installs: usize,
    /// `lsm_flush` median, p90 and maximum.
    pub flush: [Duration; 3],
    /// Manifest bytes written per timed install.
    pub manifest_bytes_per_install: f64,
    /// `Vfs::list` calls per timed install (the engine's `CheckedVfs` count).
    pub lists_per_install: f64,
}

/// Both cases and the ratio of their medians.
#[derive(Clone, Debug, Default)]
pub struct ManifestInstall {
    /// With about 10 runs in other tables.
    pub small: InstallCase,
    /// With about `runs` runs in other tables.
    pub large: InstallCase,
    /// `large.flush[0] / small.flush[0]` (exit 1: at most 2 after item 26a/3).
    pub median_ratio: f64,
}

/// Runs both cases: about 10 and about `runs` runs in other tables, `installs` timed installs
/// each.
///
/// # Panics
///
/// On engine errors.
pub fn manifest_install(runs: usize, installs: usize, seed: u64) -> ManifestInstall {
    let small = case(10, installs, seed);
    println!("{small:#?}");
    let large = case(runs, installs, seed);
    println!("{large:#?}");
    let median_ratio = large.flush[0].as_secs_f64() / small.flush[0].as_secs_f64().max(1e-9);
    ManifestInstall {
        small,
        large,
        median_ratio,
    }
}

fn insert_one(engine: &Engine, table: TableId, rng: &mut ChaCha8Rng, zipf: &Zipf, id: i64) {
    let mut tx = engine.begin();
    tx.insert(table, gen_row(rng, zipf, id)).expect("insert");
    tx.commit().expect("commit");
}

fn flush(engine: &Engine, table: TableId) {
    assert!(
        engine.lsm_freeze(table).expect("freeze"),
        "a non-empty memtable"
    );
    assert!(engine.lsm_flush(table).expect("flush"), "a frozen memtable");
}

fn case(runs: usize, installs: usize, seed: u64) -> InstallCase {
    let config = rizzdb_txn::EngineConfig {
        row_storage: RowStorage::Lsm,
        ..engine_config(None)
    };
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs, config).expect("create");
    let tables = (runs / 20).max(1);
    let flushes = (runs / (2 * tables)).clamp(1, 10);
    let create = |name: String| {
        let mut def = items_table();
        def.name = name;
        engine.create_table(def).expect("table").0
    };
    let others: Vec<TableId> = (0..tables).map(|i| create(format!("other_{i}"))).collect();
    let target = create("target".to_owned());
    // Manifest entries for every table, so flushes install durably.
    engine.checkpoint().expect("checkpoint");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let zipf = Zipf::default();
    let mut id = 0;
    for _ in 0..flushes {
        for &t in &others {
            insert_one(&engine, t, &mut rng, &zipf, id);
            id += 1;
            flush(&engine, t);
        }
    }
    let other_runs = others
        .iter()
        .map(|&t| {
            let s = engine.lsm_status(t).expect("LSM table");
            s.row_runs.iter().chain(&s.key_runs).sum::<usize>()
        })
        .sum();
    let mut times = Vec::with_capacity(installs);
    let (mut bytes, mut lists) = (0u64, 0u64);
    for i in 0..installs {
        if i % 8 == 7 {
            engine.lsm_drain_level0(target).expect("drain");
        }
        insert_one(&engine, target, &mut rng, &zipf, id);
        id += 1;
        assert!(engine.lsm_freeze(target).expect("freeze"));
        let (bytes0, lists0) = (
            engine.checkpoint_stats().manifest_bytes,
            engine.lsm_stats().vfs_lists,
        );
        let t = Instant::now();
        assert!(engine.lsm_flush(target).expect("flush"));
        times.push(t.elapsed());
        bytes += engine.checkpoint_stats().manifest_bytes - bytes0;
        lists += engine.lsm_stats().vfs_lists - lists0;
    }
    times.sort_unstable();
    let at = |q: f64| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let i = ((times.len().max(1) - 1) as f64 * q) as usize;
        times.get(i).copied().unwrap_or_default()
    };
    #[allow(clippy::cast_precision_loss)]
    let per = |n: u64| n as f64 / installs.max(1) as f64;
    // The target's rows are all present (the installs were real).
    let tx = engine.begin_read_only();
    assert!(
        tx.get_by_pk(target, &[Value::Int64(id - 1)])
            .expect("read")
            .is_some()
    );
    drop(tx);
    InstallCase {
        other_runs,
        installs,
        flush: [at(0.5), at(0.9), times.last().copied().unwrap_or_default()],
        manifest_bytes_per_install: per(bytes),
        lists_per_install: per(lists),
    }
}
