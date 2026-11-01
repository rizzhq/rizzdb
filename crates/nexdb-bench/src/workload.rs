//! The workload driver (Phase 7 spec, "Workload driver", "Runs"): writers, readers with
//! cross-path checks and shadow-oracle observations, and a control thread for GC, compaction,
//! rebuilds, checkpoints and a rolling history pin.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query, col, count_star, lit, sum};
use nexdb_core::{Error, IndexId, ProjectionId, Timestamp, Value};
use nexdb_query::{Reader, execute};
use nexdb_txn::Engine;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::shadow::{Commit, Observation, change_of};

/// The projection and index the experiment creates.
pub const PROJECTION: ProjectionId = ProjectionId::ZERO;
/// The category index.
pub const INDEX: IndexId = IndexId::ZERO;

/// Workload parameters.
#[derive(Clone, Debug)]
pub struct WorkloadConfig {
    /// Writer threads.
    pub writers: usize,
    /// Reader threads.
    pub readers: usize,
    /// Run time.
    pub duration: Duration,
    /// GC period.
    pub gc_every: Duration,
    /// Compaction request period.
    pub compact_every: Option<Duration>,
    /// Index rebuild period.
    pub rebuild_every: Option<Duration>,
    /// Checkpoint period.
    pub checkpoint_every: Option<Duration>,
    /// Run every reader query also through the applicable forced paths.
    pub cross_check: bool,
    /// Total commit attempts per second across writers (paced from intended start times);
    /// `None` is unpaced.
    pub commit_rate: Option<f64>,
    /// Rows per write transaction (inclusive range).
    pub rows_per_txn: (usize, usize),
    /// Seed.
    pub seed: u64,
}

impl Default for WorkloadConfig {
    fn default() -> Self {
        Self {
            writers: 4,
            readers: 4,
            duration: Duration::from_secs(3),
            gc_every: Duration::from_millis(100),
            compact_every: Some(Duration::from_secs(5)),
            rebuild_every: Some(Duration::from_secs(60)),
            checkpoint_every: Some(Duration::from_secs(30)),
            cross_check: true,
            commit_rate: None,
            rows_per_txn: (1, 10),
            seed: 1,
        }
    }
}

/// Run-wide counters.
#[derive(Debug, Default)]
pub struct Counters {
    /// Committed write transactions.
    pub commits: AtomicUsize,
    /// Rows written by committed transactions.
    pub rows_written: AtomicUsize,
    /// Transactions dropped after a write conflict.
    pub conflicts: AtomicUsize,
    /// Observations recorded.
    pub observations: AtomicUsize,
    /// Historical reads (`read_at`).
    pub historical: AtomicUsize,
    /// Historical reads refused as too old.
    pub too_old: AtomicUsize,
    /// Forced column executions answered / not covered.
    pub column_answered: AtomicUsize,
    /// Forced column executions not covered.
    pub column_not_covered: AtomicUsize,
    /// Forced index executions answered.
    pub index_answered: AtomicUsize,
    /// Forced index executions not covered.
    pub index_not_covered: AtomicUsize,
    /// Compaction requests, rebuild requests, checkpoints.
    pub compactions_requested: AtomicUsize,
    /// Index rebuild requests.
    pub rebuilds_requested: AtomicUsize,
    /// Checkpoints written.
    pub checkpoints: AtomicUsize,
}

/// What a run produced.
#[derive(Debug)]
pub struct Report {
    /// Committed write sets (for the shadow oracle).
    pub commits: Vec<Commit>,
    /// Reader observations.
    pub observations: Vec<Observation>,
    /// Counters.
    pub counters: Counters,
    /// Wall time.
    pub elapsed: Duration,
}

fn aggregate_query() -> Query {
    Query::table("items")
        .group_by(["category"])
        .agg(count_star())
        .agg(sum("value"))
}

fn facet_query(category: &Arc<str>) -> Query {
    Query::table("items")
        .filter(col("category").eq(lit(Value::Text(category.clone()))))
        .agg(count_star())
}

/// Runs `q` on the row path and, with `cross_check`, on `paths`; the forced results must equal
/// the row result.
fn run_checked(
    reader: &impl Reader,
    q: &Query,
    paths: &[AccessPath],
    cross_check: bool,
    counters: &Counters,
) -> nexdb_core::query::ResultSet {
    let row = execute(reader, &q.clone().force_access_path(AccessPath::Row)).expect("row path");
    if cross_check {
        for path in paths {
            match execute(reader, &q.clone().force_access_path(*path)) {
                Ok(result) => {
                    assert_eq!(result, row, "{path:?} diverges from the row path: {q:?}");
                    match path {
                        AccessPath::Column => &counters.column_answered,
                        _ => &counters.index_answered,
                    }
                    .fetch_add(1, Ordering::Relaxed);
                }
                Err(Error::NotCovered { .. }) => {
                    match path {
                        AccessPath::Column => &counters.column_not_covered,
                        _ => &counters.index_not_covered,
                    }
                    .fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => panic!("{path:?}: {e:?}"),
            }
        }
    }
    row
}

/// One reader step at the reader's snapshot `ts`.
fn observe(
    reader: &impl Reader,
    ts: Timestamp,
    rng: &mut ChaCha8Rng,
    zipf: &Zipf,
    max_key: i64,
    cfg: &WorkloadConfig,
    counters: &Counters,
) -> Observation {
    match rng.random_range(0..10) {
        0..=5 => {
            let key = rng.random_range(0..max_key.max(1));
            let row = reader
                .get_by_pk(ITEMS, &Value::Int64(key))
                .expect("point read")
                .map(|(_, row)| {
                    let (_, change) = change_of(&row);
                    change.expect("a put")
                });
            Observation::Point { ts, key, row }
        }
        6 => {
            let result = run_checked(
                reader,
                &aggregate_query(),
                &[AccessPath::Column],
                cfg.cross_check,
                counters,
            );
            let groups = result
                .rows
                .into_iter()
                .map(|r| {
                    let Value::Text(c) = &r[0] else {
                        panic!("category")
                    };
                    let Value::Int64(n) = r[1] else {
                        panic!("count")
                    };
                    let sum = match r[2] {
                        Value::Int64(s) => Some(s),
                        _ => None,
                    };
                    (c.clone(), n, sum)
                })
                .collect();
            Observation::Aggregate { ts, groups }
        }
        _ => {
            let category = zipf.name(zipf.sample(rng)).clone();
            let result = run_checked(
                reader,
                &facet_query(&category),
                &[AccessPath::Index, AccessPath::Column],
                cfg.cross_check,
                counters,
            );
            let Value::Int64(count) = result.rows[0][0] else {
                panic!("count")
            };
            Observation::Facet {
                ts,
                category,
                count,
            }
        }
    }
}

/// Runs the workload on a loaded engine whose ids are `0..rows`.
///
/// # Panics
///
/// On any divergence between access paths, or an unexpected engine error.
pub fn run(engine: &Engine, rows: i64, cfg: &WorkloadConfig) -> Report {
    let zipf = Zipf::default();
    let next_id = AtomicI64::new(rows);
    let done = AtomicBool::new(false);
    let commits = Mutex::new(Vec::new());
    let observations = Mutex::new(Vec::new());
    let counters = Counters::default();
    let pin_ts = AtomicU64::new(engine.visible_ts().get());
    let started = Instant::now();
    std::thread::scope(|scope| {
        for w in 0..cfg.writers {
            let (zipf, next_id, done, commits, counters) =
                (&zipf, &next_id, &done, &commits, &counters);
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed * 1000 + w as u64);
                #[allow(clippy::cast_precision_loss)]
                let interval = cfg
                    .commit_rate
                    .map(|r| Duration::from_secs_f64(cfg.writers as f64 / r));
                let mut intended = Instant::now();
                while !done.load(Ordering::Acquire) {
                    if let Some(interval) = interval {
                        intended += interval;
                        if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                    }
                    let mut tx = engine.begin();
                    let mut changes = Vec::new();
                    let mut failed = false;
                    for _ in 0..rng.random_range(cfg.rows_per_txn.0..=cfg.rows_per_txn.1) {
                        let roll = rng.random_range(0..100);
                        let result = if roll < 20 {
                            let id = next_id.fetch_add(1, Ordering::Relaxed);
                            let row = gen_row(&mut rng, zipf, id);
                            changes.push(change_of(&row));
                            tx.insert(ITEMS, row).map(|_| ())
                        } else {
                            let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                            match tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read") {
                                None => Ok(()),
                                Some((rid, _)) if roll < 30 => {
                                    changes.push((key, None));
                                    tx.delete(ITEMS, rid)
                                }
                                Some((rid, old)) => {
                                    let mut values = old.values().to_vec();
                                    values[2] = Value::Int64(rng.random_range(0..1_000_000));
                                    if rng.random_bool(0.3) {
                                        values[1] =
                                            Value::Text(zipf.name(zipf.sample(&mut rng)).clone());
                                    }
                                    let row = nexdb_core::Row::new(values);
                                    changes.push(change_of(&row));
                                    tx.update(ITEMS, rid, row)
                                }
                            }
                        };
                        match result {
                            Ok(()) => {}
                            Err(Error::WriteConflict { .. }) => {
                                failed = true;
                                break;
                            }
                            Err(e) => panic!("write: {e:?}"),
                        }
                    }
                    if failed || changes.is_empty() {
                        counters
                            .conflicts
                            .fetch_add(usize::from(failed), Ordering::Relaxed);
                        continue;
                    }
                    match tx.commit() {
                        Ok(Some(ts)) => {
                            counters.commits.fetch_add(1, Ordering::Relaxed);
                            counters
                                .rows_written
                                .fetch_add(changes.len(), Ordering::Relaxed);
                            commits
                                .lock()
                                .expect("commits")
                                .push(Commit { ts, changes });
                        }
                        Ok(None) => {}
                        Err(Error::WriteConflict { .. }) => {
                            counters.conflicts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => panic!("commit: {e:?}"),
                    }
                }
            });
        }
        for r in 0..cfg.readers {
            let (zipf, next_id, done, observations, counters, pin_ts) =
                (&zipf, &next_id, &done, &observations, &counters, &pin_ts);
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed * 1000 + 500 + r as u64);
                let mut local = Vec::new();
                while !done.load(Ordering::Acquire) {
                    let max_key = next_id.load(Ordering::Relaxed);
                    let obs = if rng.random_bool(0.2) {
                        let lo = pin_ts.load(Ordering::Acquire);
                        let hi = engine.visible_ts().get();
                        let ts = Timestamp::new(rng.random_range(lo..=hi.max(lo)));
                        counters.historical.fetch_add(1, Ordering::Relaxed);
                        match engine.read_at(ts) {
                            Ok(view) => observe(&view, ts, &mut rng, zipf, max_key, cfg, counters),
                            Err(Error::SnapshotTooOld { .. }) => {
                                counters.too_old.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            Err(e) => panic!("read_at: {e:?}"),
                        }
                    } else {
                        let tx = engine.begin();
                        let ts = tx.snapshot().read_ts;
                        observe(&tx, ts, &mut rng, zipf, max_key, cfg, counters)
                    };
                    local.push(obs);
                }
                counters
                    .observations
                    .fetch_add(local.len(), Ordering::Relaxed);
                observations.lock().expect("observations").extend(local);
            });
        }
        // Control thread: GC, compaction, rebuilds, checkpoints, rolling history pin.
        scope.spawn(|| {
            let mut history = engine.read_at(engine.visible_ts()).expect("pin");
            let (mut last_pin, mut last_compact, mut last_rebuild, mut last_ckpt) = (
                Instant::now(),
                Instant::now(),
                Instant::now(),
                Instant::now(),
            );
            while started.elapsed() < cfg.duration {
                std::thread::sleep(cfg.gc_every);
                if last_pin.elapsed() >= Duration::from_secs(1) {
                    let fresh = engine.read_at(engine.visible_ts()).expect("pin");
                    pin_ts.store(fresh.snapshot().read_ts.get(), Ordering::Release);
                    history = fresh;
                    last_pin = Instant::now();
                }
                engine.gc();
                if cfg
                    .compact_every
                    .is_some_and(|d| last_compact.elapsed() >= d)
                {
                    engine.compact(PROJECTION);
                    counters
                        .compactions_requested
                        .fetch_add(1, Ordering::Relaxed);
                    last_compact = Instant::now();
                }
                if cfg
                    .rebuild_every
                    .is_some_and(|d| last_rebuild.elapsed() >= d)
                {
                    engine.rebuild_index(INDEX);
                    counters.rebuilds_requested.fetch_add(1, Ordering::Relaxed);
                    last_rebuild = Instant::now();
                }
                if cfg
                    .checkpoint_every
                    .is_some_and(|d| last_ckpt.elapsed() >= d)
                {
                    engine.checkpoint().expect("checkpoint");
                    counters.checkpoints.fetch_add(1, Ordering::Relaxed);
                    last_ckpt = Instant::now();
                }
            }
            drop(history);
            done.store(true, Ordering::Release);
        });
    });
    Report {
        commits: commits.into_inner().expect("commits"),
        observations: observations.into_inner().expect("observations"),
        counters,
        elapsed: started.elapsed(),
    }
}

/// The engine configuration of every run (Phase 7 spec, "Data").
pub fn engine_config(
    executor: Option<std::sync::Arc<dyn nexdb_txn::Executor>>,
) -> nexdb_txn::EngineConfig {
    nexdb_txn::EngineConfig {
        durable: nexdb_log::DurableConfig {
            segment_size: 4 << 20,
            phase_probe: None,
        },
        stream_capacity: 65_536,
        executor,
        ..nexdb_txn::EngineConfig::default()
    }
}

/// Creates the table, loads `rows` rows, then creates the projection and index, waits until
/// both cover the load, compacts and collects. Returns the load's commits.
///
/// # Panics
///
/// On engine errors or if the representations do not catch up within ten minutes.
pub fn setup(engine: &Engine, rows: i64, seed: u64) -> Vec<Commit> {
    use nexdb_core::ColumnId;
    engine
        .create_table(crate::data::items_table())
        .expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let commits = crate::data::load(engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load");
    engine
        .create_projection(
            "items_p",
            ITEMS,
            vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
        )
        .expect("projection");
    engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("index");
    let wait = Duration::from_secs(600);
    let ts = engine.visible_ts();
    assert!(
        engine.wait_for_coverage(PROJECTION, ts, wait),
        "projection built"
    );
    assert!(engine.wait_for_index(INDEX, ts, wait), "index built");
    let before = engine
        .projection_stats()
        .compactions
        .load(Ordering::Relaxed);
    engine.compact(PROJECTION);
    let deadline = Instant::now() + wait;
    while engine
        .projection_stats()
        .compactions
        .load(Ordering::Relaxed)
        == before
    {
        assert!(Instant::now() < deadline, "compaction finished");
        engine.maintain();
        std::thread::sleep(Duration::from_millis(1));
    }
    engine.gc();
    commits
}
