//! `recovery` (Phase 29a, criterion 5: out of `crash`, which needs the `verify` feature): the
//! Phase 7 crash-and-recovery timing ([`recovery_times`]) and Phase 14 exit criterion 3's pair
//! ([`recovery_loaded_vs_rebuilt`]). The measurement build runs the loaded arm only; the
//! rebuilt arm and the ratio need `TestHooks::load_representations`, so `verify`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

use crate::data::ITEMS;
use crate::workload::{INDEX, engine_config, setup};

/// Timings of one crash and recovery at scale (`recovery-1m`).
#[derive(Debug)]
pub struct RecoveryTimes {
    /// Rows.
    pub rows: i64,
    /// Writing the checkpoint before the crash.
    pub checkpoint: Duration,
    /// Durable checkpoint, manifest and WAL bytes on the file system before the crash.
    pub bytes: usize,
    /// `Engine::open` (checkpoint load, WAL replay, re-persist).
    pub open: Duration,
    /// Rebuilding the index after recovery.
    pub rebuild: Duration,
}

/// Loads `rows`, checkpoints, commits `tail` more transactions, crashes, recovers and rebuilds.
///
/// # Panics
///
/// On engine errors.
pub fn recovery_times(rows: i64, tail: usize, seed: u64) -> RecoveryTimes {
    let vfs = SimVfs::new(seed);
    let engine = Engine::create(Arc::new(vfs.clone()), engine_config(None)).expect("create");
    setup(&engine, rows, seed);
    let t = Instant::now();
    engine.checkpoint().expect("checkpoint");
    let checkpoint = t.elapsed();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    for _ in 0..tail {
        let mut tx = engine.begin();
        let key = rng.random_range(0..rows);
        if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(rng.random_range(0..1_000_000));
            tx.update(ITEMS, rid, rizzdb_core::Row::new(values))
                .expect("update");
        }
        tx.commit().expect("commit");
    }
    drop(engine);
    let bytes = vfs.durable_bytes();
    let crashed = vfs.crash(seed);
    let t = Instant::now();
    let engine = Engine::open(Arc::new(crashed), engine_config(None)).expect("recover");
    let open = t.elapsed();
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(600);
    let t = Instant::now();
    assert!(engine.wait_for_index(INDEX, ts, wait));
    let rebuild = t.elapsed();
    RecoveryTimes {
        rows,
        checkpoint,
        bytes,
        open,
        rebuild,
    }
}

/// One open of [`recovery_loaded_vs_rebuilt`].
#[derive(Debug, Default)]
pub struct RecoveryOpen {
    /// `Engine::open`.
    pub open: Duration,
    /// From the start of `open` until the index covers `visible_ts` (the criterion's figure).
    pub covered: Duration,
    /// Representations loaded at open, and rebuilt (with the reason).
    pub loaded: usize,
    /// Representations rebuilt after open, with the reason.
    pub rebuilt: Vec<String>,
    /// `IndexStats::builds` after the index covered.
    pub builds: usize,
    /// Index file bytes the loads read, and the load time.
    pub bytes_read: u64,
    /// Loading the derived files.
    pub load: Duration,
    /// Loaded dirty-set rows settled at the end of replay, and the settle time.
    pub settle: (u64, Duration),
    /// Phase 26 (exit 11, decision log row 33(d)): open handles of run files once the index
    /// covered, and per million loaded rows.
    pub open_run_handles: (usize, f64),
}

/// [`recovery_loaded_vs_rebuilt`]'s figures (Phase 14 exit criterion 3).
#[derive(Debug, Default)]
pub struct LoadedRecovery {
    /// Rows loaded.
    pub rows: i64,
    /// Rows whose category the tail changed under a held read-only snapshot (0: no tail).
    pub dirty_updates: usize,
    /// Durable bytes on the file system at close.
    pub bytes: usize,
    /// The open that loads the representations.
    pub loaded: RecoveryOpen,
    /// The open of the same database with `load_representations = false` (forced rebuild;
    /// only with the `verify` feature).
    #[cfg(feature = "verify")]
    pub rebuilt: RecoveryOpen,
    /// `loaded.covered / rebuilt.covered` (target ≤ 0.5; only with the `verify` feature).
    #[cfg(feature = "verify")]
    pub ratio: f64,
}

fn open_and_cover(
    vfs: &SimVfs,
    seed: u64,
    load: bool,
    storage: RowStorage,
    rows: i64,
) -> RecoveryOpen {
    let config = recovery_config(storage, load);
    let crashed = vfs.crash(seed);
    let t = Instant::now();
    let engine = Engine::open(Arc::new(crashed.clone()), config).expect("recover");
    let open = t.elapsed();
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(600);
    assert!(engine.wait_for_index(INDEX, ts, wait));
    let covered = t.elapsed();
    let report = engine.recovery_report();
    let builds = engine
        .index_stats()
        .builds
        .load(std::sync::atomic::Ordering::Relaxed);
    let handles = crashed.open_handles_ending(".run");
    #[allow(clippy::cast_precision_loss)]
    let per_million = handles as f64 * 1e6 / rows.max(1) as f64;
    RecoveryOpen {
        open_run_handles: (handles, per_million),
        open,
        covered,
        loaded: report.derived_loaded.len(),
        rebuilt: report
            .derived_rebuilt
            .iter()
            .map(|(k, why)| format!("{k:?}: {why}"))
            .collect(),
        builds,
        bytes_read: report.derived_bytes_read,
        load: Duration::from_nanos(report.load_nanos),
        settle: (
            report.settle_rows,
            Duration::from_nanos(report.settle_nanos),
        ),
    }
}

/// Phase 14 exit criterion 3, measured: the L1 table (`rows` rows, LSM storage, `SimVfs`) with
/// its index (Phase 25b: no projection), closed after `checkpoint_flushing()` (nothing
/// replayed, no re-persist in the timed path), opened twice from the same durable state: once
/// loading the representations, once with `TestHooks::load_representations = false` (the
/// rebuilt arm, only with the `verify` feature; Phase 29a). Each figure is the time from `open`
/// until the index covers `visible_ts`.
///
/// With `dirty_updates > 0` (the large-D run, no target): a read-only snapshot is held while
/// that many single-row category updates of random keys commit (100 per transaction) and while
/// `checkpoint_flushing()` writes the index, so its dirty set holds every changed row and the
/// loaded open settles them.
///
/// # Panics
///
/// On engine errors, if a loaded open rebuilt anything, or if a representation does not cover
/// within ten minutes.
pub fn recovery_loaded_vs_rebuilt(
    rows: i64,
    dirty_updates: usize,
    seed: u64,
    storage: RowStorage,
) -> LoadedRecovery {
    assert!(
        storage.is_lsm(),
        "the loaded-recovery pair needs LSM or column tables"
    );
    let vfs = SimVfs::new(seed);
    let config = EngineConfig {
        row_storage: storage,
        ..engine_config(None)
    };
    let engine = Engine::create(Arc::new(vfs.clone()), config).expect("create");
    setup(&engine, rows, seed);
    let snapshot = (dirty_updates > 0).then(|| engine.begin_read_only());
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let zipf = crate::data::Zipf::default();
    let mut done = 0;
    while done < dirty_updates {
        let mut tx = engine.begin();
        for _ in 0..100.min(dirty_updates - done) {
            let key = rng.random_range(0..rows);
            if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
                let mut values = old.values().to_vec();
                values[1] = Value::Text(zipf.name(zipf.sample(&mut rng)).clone());
                tx.update(ITEMS, rid, rizzdb_core::Row::new(values))
                    .expect("update");
            }
            done += 1;
        }
        tx.commit().expect("commit");
    }
    engine.checkpoint_flushing().expect("checkpoint");
    drop(snapshot);
    drop(engine);
    let loaded = open_and_cover(&vfs, seed, true, storage, rows);
    assert!(
        loaded.rebuilt.is_empty() && loaded.loaded == 1 && loaded.builds == 0,
        "the loaded open rebuilt: {loaded:?}"
    );
    #[cfg(feature = "verify")]
    let rebuilt = open_and_cover(&vfs, seed, false, storage, rows);
    #[cfg(feature = "verify")]
    let ratio = loaded.covered.as_secs_f64() / rebuilt.covered.as_secs_f64();
    LoadedRecovery {
        rows,
        dirty_updates,
        bytes: vfs.durable_bytes(),
        loaded,
        #[cfg(feature = "verify")]
        rebuilt,
        #[cfg(feature = "verify")]
        ratio,
    }
}

/// The configuration of one open of the pair: `load = false` is the rebuilt arm
/// (`TestHooks::load_representations`).
#[cfg(feature = "verify")]
fn recovery_config(storage: RowStorage, load: bool) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        test: rizzdb_txn::TestHooks {
            load_representations: load,
            ..engine_config(None).test
        },
        ..engine_config(None)
    }
}

/// The configuration of the loaded arm (the only one without the `verify` feature).
#[cfg(not(feature = "verify"))]
fn recovery_config(storage: RowStorage, load: bool) -> EngineConfig {
    assert!(load, "the rebuilt arm needs the verify feature");
    EngineConfig {
        row_storage: storage,
        ..engine_config(None)
    }
}
