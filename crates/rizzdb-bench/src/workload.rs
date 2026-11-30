//! The workload driver (Phase 7 spec, "Workload driver", "Runs"): writers, readers with
//! cross-path checks and shadow-oracle observations, and a control thread for GC, compaction,
//! rebuilds, checkpoints and a rolling history pin.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::validation::Validator;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{Error, IndexId, Timestamp, Value};
use rizzdb_query::{AccessPath, Query, col, count_star, lit, sum};
use rizzdb_query::{Reader, execute, execute_traced};
use rizzdb_txn::Engine;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::shadow::{Commit, Observation, Shadow, change_of};

/// The category index the experiment creates (Phase 25b: the projection `items_p` is deleted).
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
    /// Counts the run must reach before it stops: it runs at least `duration` and until this
    /// holds, so a slow machine does not end a run before it covered anything. `None` stops
    /// at `duration`.
    pub until: Option<fn(&Counters) -> bool>,
    /// Hard stop, even if `until` does not hold yet.
    pub max_duration: Duration,
    /// GC period.
    pub gc_every: Duration,
    /// Index rebuild period.
    pub rebuild_every: Option<Duration>,
    /// Phase 30a item 24: a rebuild once the index answered this many forced reads since the
    /// last rebuild (counted, so a loaded host cannot rebuild the index faster than it
    /// answers); beside `rebuild_every`. `None` is off. The forced index reads run only with
    /// `cross_check`, so without it this never fires.
    pub rebuild_after_index_reads: Option<usize>,
    /// Checkpoint period.
    pub checkpoint_every: Option<Duration>,
    /// Phase 30a item 24: a checkpoint every this many commits; beside `checkpoint_every`.
    /// `None` is off.
    pub checkpoint_after_commits: Option<usize>,
    /// Run every reader query also through the applicable forced paths.
    pub cross_check: bool,
    /// Total commit attempts per second across writers (paced from intended start times);
    /// `None` is unpaced.
    pub commit_rate: Option<f64>,
    /// Rows per write transaction (inclusive range).
    pub rows_per_txn: (usize, usize),
    /// Streaming shadow-oracle round period.
    pub oracle_every: Duration,
    /// Seed.
    pub seed: u64,
}

impl Default for WorkloadConfig {
    fn default() -> Self {
        Self {
            writers: 4,
            readers: 4,
            duration: Duration::from_secs(3),
            until: None,
            max_duration: Duration::MAX,
            gc_every: Duration::from_millis(100),
            rebuild_every: Some(Duration::from_secs(60)),
            rebuild_after_index_reads: None,
            checkpoint_every: Some(Duration::from_secs(30)),
            checkpoint_after_commits: None,
            cross_check: true,
            commit_rate: None,
            rows_per_txn: (1, 10),
            oracle_every: Duration::from_secs(5),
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
    /// Forced table-columns executions answered (Phase 25b: the forced projection path is
    /// deleted).
    pub columns_answered: AtomicUsize,
    /// Forced table-columns executions not covered (the table's store answers every snapshot:
    /// expected 0).
    pub columns_not_covered: AtomicUsize,
    /// Forced index executions answered.
    pub index_answered: AtomicUsize,
    /// Forced index executions not covered.
    pub index_not_covered: AtomicUsize,
    /// Unforced (automatically planned) executions, checked against the row path.
    pub auto_answered: AtomicUsize,
    /// Unforced executions that fell back to the row store after `NotCovered`.
    pub auto_fallbacks: AtomicUsize,
    /// Index rebuild requests.
    pub rebuilds_requested: AtomicUsize,
    /// Checkpoints written.
    pub checkpoints: AtomicUsize,
    /// Streaming shadow-oracle rounds.
    pub oracle_rounds: AtomicUsize,
}

/// What a run produced.
#[derive(Debug)]
pub struct Report {
    /// Observations checked by the shadow oracle.
    pub checked: usize,
    /// The first divergence, if any.
    pub divergence: Option<String>,
    /// `(seconds, resident bytes, oracle items pending)` sampled at each oracle round.
    pub memory: Vec<(u64, u64, usize)>,
    /// Counters.
    pub counters: Counters,
    /// Wall time.
    pub elapsed: Duration,
}

/// The page size `/proc/self/statm` counts in: from the kernel's `KernelPageSize` of the first
/// mapping in `/proc/self/smaps`, 4 KiB if unavailable.
fn page_size() -> u64 {
    std::fs::read_to_string("/proc/self/smaps")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("KernelPageSize:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map_or(4_096, |kb| kb * 1_024)
}

/// Process resident set size in bytes (Linux), 0 if unavailable.
pub fn resident_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * page_size())
}

/// Ends the run when the owning thread panics, so a failed assertion is reported at once
/// instead of freezing the oracle's watermark (the thread's marker stays set) until the end.
struct StopOnPanic<'a>(&'a AtomicBool);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

/// No operation in flight.
const IDLE: u64 = u64::MAX;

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

/// Runs `q` on the row path and, with `cross_check`, on `paths` and unforced; the forced and
/// automatically planned results must equal the row result.
fn run_checked(
    reader: &impl Reader,
    q: &Query,
    paths: &[AccessPath],
    cross_check: bool,
    counters: &Counters,
) -> rizzdb_query::ResultSet {
    let row = execute(reader, &q.clone().force_access_path(AccessPath::Row)).expect("row path");
    if cross_check {
        for path in paths {
            match execute(reader, &q.clone().force_access_path(*path)) {
                Ok(result) => {
                    assert_eq!(result, row, "{path:?} diverges from the row path: {q:?}");
                    match path {
                        AccessPath::TableColumns => &counters.columns_answered,
                        _ => &counters.index_answered,
                    }
                    .fetch_add(1, Ordering::Relaxed);
                }
                Err(Error::NotCovered { .. }) => {
                    match path {
                        AccessPath::TableColumns => &counters.columns_not_covered,
                        _ => &counters.index_not_covered,
                    }
                    .fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => panic!("{path:?}: {e:?}"),
            }
        }
        let (auto, trace) = execute_traced(reader, q).expect("automatic path");
        assert_eq!(
            auto, row,
            "automatic path {trace:?} diverges from the row path: {q:?}"
        );
        counters.auto_answered.fetch_add(1, Ordering::Relaxed);
        if trace.fallback {
            counters.auto_fallbacks.fetch_add(1, Ordering::Relaxed);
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
                .get_by_pk(ITEMS, &[Value::Int64(key)])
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
                &[AccessPath::TableColumns],
                cfg.cross_check,
                counters,
            );
            let groups = result
                .rows()
                .map(|r| {
                    let Value::Text(c) = r.get(0) else {
                        panic!("category")
                    };
                    let Value::Int64(n) = r.get(1) else {
                        panic!("count")
                    };
                    let sum = match r.get(2) {
                        Value::Int64(s) => Some(s),
                        _ => None,
                    };
                    (c, n, sum)
                })
                .collect();
            Observation::Aggregate { ts, groups }
        }
        _ => {
            let category = zipf.name(zipf.sample(rng)).clone();
            let result = run_checked(
                reader,
                &facet_query(&category),
                &[AccessPath::Index, AccessPath::TableColumns],
                cfg.cross_check,
                counters,
            );
            let Some(Value::Int64(count)) = result.rows().next().map(|r| r.get(0)) else {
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

/// Runs the workload on a loaded engine whose ids are `0..rows`, checking every observation
/// with the streaming shadow oracle seeded with the load's `initial` commits.
///
/// The oracle's watermark: every writer and reader publishes, before it starts, a timestamp at
/// or below anything it will report (`visible_ts` for writers and current snapshots, the
/// history pin for historical reads); `IDLE` otherwise. Reading `visible_ts` first and then the
/// markers gives a watermark below which nothing more can arrive.
///
/// # Panics
///
/// On any divergence between access paths, or an unexpected engine error.
#[allow(clippy::too_many_lines)]
pub fn run(engine: &Engine, rows: i64, cfg: &WorkloadConfig, initial: Vec<Commit>) -> Report {
    let zipf = Zipf::default();
    let next_id = AtomicI64::new(rows);
    let done = AtomicBool::new(false);
    let shadow = Mutex::new(Shadow::default());
    for c in initial {
        shadow.lock().expect("shadow").commit(c);
    }
    let markers: Vec<AtomicU64> = (0..cfg.writers + cfg.readers)
        .map(|_| AtomicU64::new(IDLE))
        .collect();
    let divergence: Mutex<Option<String>> = Mutex::new(None);
    let gate = std::sync::RwLock::new(());
    let memory = Mutex::new(Vec::new());
    let counters = Counters::default();
    let pin_ts = AtomicU64::new(engine.visible_ts().get());
    let started = Instant::now();
    std::thread::scope(|scope| {
        for (w, marker) in markers[..cfg.writers].iter().enumerate() {
            let (zipf, next_id, done, shadow, counters) =
                (&zipf, &next_id, &done, &shadow, &counters);
            scope.spawn(move || {
                let _stop = StopOnPanic(done);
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
                    marker.store(engine.visible_ts().get(), Ordering::SeqCst);
                    let mut tx = engine.begin();
                    let mut changes = Vec::new();
                    let mut failed = false;
                    for _ in 0..rng.random_range(cfg.rows_per_txn.0..=cfg.rows_per_txn.1) {
                        let roll = rng.random_range(0..100);
                        let result = if roll < 15 {
                            let id = next_id.fetch_add(1, Ordering::Relaxed);
                            let row = gen_row(&mut rng, zipf, id);
                            changes.push(change_of(&row));
                            tx.insert(ITEMS, row).map(|_| ())
                        } else {
                            let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                            match tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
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
                                    let row = rizzdb_core::Row::new(values);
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
                        marker.store(IDLE, Ordering::SeqCst);
                        continue;
                    }
                    match tx.commit() {
                        Ok(Some(ts)) => {
                            counters.commits.fetch_add(1, Ordering::Relaxed);
                            counters
                                .rows_written
                                .fetch_add(changes.len(), Ordering::Relaxed);
                            shadow
                                .lock()
                                .expect("shadow")
                                .commit(Commit { ts, changes });
                        }
                        Ok(None) => {}
                        Err(Error::WriteConflict { .. }) => {
                            counters.conflicts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => panic!("commit: {e:?}"),
                    }
                    marker.store(IDLE, Ordering::SeqCst);
                }
            });
        }
        for r in 0..cfg.readers {
            let (zipf, next_id, done, shadow, counters, pin_ts, gate) =
                (&zipf, &next_id, &done, &shadow, &counters, &pin_ts, &gate);
            let marker = &markers[cfg.writers + r];
            scope.spawn(move || {
                let _stop = StopOnPanic(done);
                let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed * 1000 + 500 + r as u64);
                while !done.load(Ordering::Acquire) {
                    let max_key = next_id.load(Ordering::Relaxed);
                    let historical = rng.random_bool(0.2);
                    // Under the gate, so the oracle never computes a watermark between loading
                    // the lower bound and publishing it.
                    let lo = {
                        let _gate = gate.read().expect("gate");
                        let lo = if historical {
                            pin_ts.load(Ordering::SeqCst)
                        } else {
                            engine.visible_ts().get()
                        };
                        marker.store(lo, Ordering::SeqCst);
                        lo
                    };
                    let obs = if historical {
                        let hi = engine.visible_ts().get();
                        let ts = Timestamp::new(rng.random_range(lo..=hi.max(lo)));
                        counters.historical.fetch_add(1, Ordering::Relaxed);
                        match engine.read_at(ts) {
                            Ok(view) => observe(&view, ts, &mut rng, zipf, max_key, cfg, counters),
                            Err(Error::SnapshotTooOld { .. }) => {
                                counters.too_old.fetch_add(1, Ordering::Relaxed);
                                marker.store(IDLE, Ordering::SeqCst);
                                continue;
                            }
                            Err(e) => panic!("read_at: {e:?}"),
                        }
                    } else {
                        let tx = engine.begin();
                        let ts = tx.snapshot().read_ts;
                        observe(&tx, ts, &mut rng, zipf, max_key, cfg, counters)
                    };
                    shadow.lock().expect("shadow").observe(obs);
                    counters.observations.fetch_add(1, Ordering::Relaxed);
                    marker.store(IDLE, Ordering::SeqCst);
                }
            });
        }
        // Control thread: GC, compaction, rebuilds, checkpoints, rolling history pin.
        scope.spawn(|| {
            let _stop = StopOnPanic(&done);
            // Every committed record is checked against the row-level rules (Phase 10 spec,
            // "Shadow validator").
            let mut validator = Validator::attach(engine);
            let mut history = engine.read_at(engine.visible_ts()).expect("pin");
            let (mut last_pin, mut last_rebuild, mut last_ckpt) =
                (Instant::now(), Instant::now(), Instant::now());
            // The counts at the last rebuild and checkpoint (the counted triggers).
            let (mut reads_at_rebuild, mut commits_at_ckpt) = (0, 0);
            let mut last_oracle = Instant::now();
            let oracle_round = |shadow: &Mutex<Shadow>| {
                let watermark = {
                    let _gate = gate.write().expect("gate");
                    // Historical reads start at or above the history pin.
                    let visible = engine.visible_ts().get().min(pin_ts.load(Ordering::SeqCst));
                    markers
                        .iter()
                        .map(|m| m.load(Ordering::SeqCst))
                        .fold(visible, u64::min)
                };
                let mut s = shadow.lock().expect("shadow");
                if let Err(e) = s.advance(Timestamp::new(watermark)) {
                    divergence.lock().expect("divergence").get_or_insert(e);
                }
                counters.oracle_rounds.fetch_add(1, Ordering::Relaxed);
                memory.lock().expect("memory").push((
                    started.elapsed().as_secs(),
                    resident_bytes(),
                    s.pending(),
                ));
            };
            let finished = || {
                let elapsed = started.elapsed();
                elapsed >= cfg.max_duration
                    || (elapsed >= cfg.duration && cfg.until.is_none_or(|until| until(&counters)))
            };
            while !finished() && !done.load(Ordering::Acquire) {
                std::thread::sleep(cfg.gc_every);
                validator.drain();
                if last_oracle.elapsed() >= cfg.oracle_every {
                    oracle_round(&shadow);
                    last_oracle = Instant::now();
                }
                if last_pin.elapsed() >= Duration::from_secs(1) {
                    let fresh = engine.read_at(engine.visible_ts()).expect("pin");
                    pin_ts.store(fresh.snapshot().read_ts.get(), Ordering::Release);
                    history = fresh;
                    last_pin = Instant::now();
                }
                engine.gc();
                let reads = counters.index_answered.load(Ordering::Relaxed);
                if cfg
                    .rebuild_every
                    .is_some_and(|d| last_rebuild.elapsed() >= d)
                    || cfg
                        .rebuild_after_index_reads
                        .is_some_and(|k| reads - reads_at_rebuild >= k)
                {
                    engine.rebuild_index(INDEX);
                    counters.rebuilds_requested.fetch_add(1, Ordering::Relaxed);
                    last_rebuild = Instant::now();
                    reads_at_rebuild = reads;
                }
                let commits = counters.commits.load(Ordering::Relaxed);
                if cfg
                    .checkpoint_every
                    .is_some_and(|d| last_ckpt.elapsed() >= d)
                    || cfg
                        .checkpoint_after_commits
                        .is_some_and(|n| commits - commits_at_ckpt >= n)
                {
                    engine.checkpoint().expect("checkpoint");
                    counters.checkpoints.fetch_add(1, Ordering::Relaxed);
                    last_ckpt = Instant::now();
                    commits_at_ckpt = commits;
                }
            }
            drop(history);
            done.store(true, Ordering::Release);
        });
    });
    let mut shadow = shadow.into_inner().expect("shadow");
    let mut divergence = divergence.into_inner().expect("divergence");
    if divergence.is_none()
        && let Err(e) = shadow.advance(Timestamp::new(u64::MAX))
    {
        divergence = Some(e);
    }
    Report {
        checked: shadow.checked(),
        divergence,
        memory: memory.into_inner().expect("memory"),
        counters,
        elapsed: started.elapsed(),
    }
}

/// The LSM settings every bench engine uses: [`rizzdb_txn::LsmConfig::standard`] unless
/// [`set_bench_lsm`] chose others (`rizzdb-experiment --lsm tiny`), never
/// `LsmConfig::default()`, so `RIZZDB_LSM_TINY` cannot change a measurement (agent code review
/// of Phase 13b item 7).
pub fn bench_lsm() -> rizzdb_txn::LsmConfig {
    *BENCH_LSM.get_or_init(rizzdb_txn::LsmConfig::standard)
}

static BENCH_LSM: std::sync::OnceLock<rizzdb_txn::LsmConfig> = std::sync::OnceLock::new();

/// Sets [`bench_lsm`] for this process (before the first engine). Returns `false` if it was
/// already set (or read) to other settings.
pub fn set_bench_lsm(config: rizzdb_txn::LsmConfig) -> bool {
    *BENCH_LSM.get_or_init(|| config) == config
}

/// The engine configuration of every run (Phase 7 spec, "Data"), with [`bench_lsm`].
pub fn engine_config(
    executor: Option<std::sync::Arc<dyn rizzdb_txn::Executor>>,
) -> rizzdb_txn::EngineConfig {
    rizzdb_txn::EngineConfig {
        lsm: bench_lsm(),
        durable: rizzdb_log::DurableConfig {
            segment_size: 4 << 20,
            ..rizzdb_log::DurableConfig::default()
        },
        stream_capacity: 65_536,
        maintenance: executor.map_or(
            rizzdb_txn::Maintenance::Manual,
            rizzdb_txn::Maintenance::Executor,
        ),
        ..rizzdb_txn::EngineConfig::default()
    }
}

/// Creates the table, loads `rows` rows, then creates the category index, waits until it covers
/// the load and collects. Returns the load's commits (Phase 25b: the projection `items_p` and
/// its compaction are deleted).
///
/// # Panics
///
/// On engine errors or if the representations do not catch up within ten minutes.
pub fn setup(engine: &Engine, rows: i64, seed: u64) -> Vec<Commit> {
    setup_with(engine, rows, seed, true)
}

/// [`setup`], creating the index only if `representations` (the latency run's control run has
/// none).
///
/// # Panics
///
/// As [`setup`].
pub fn setup_with(engine: &Engine, rows: i64, seed: u64, representations: bool) -> Vec<Commit> {
    setup_reps(
        engine,
        rows,
        seed,
        if representations {
            Representations::IndexOnly
        } else {
            Representations::None
        },
    )
}

/// Which representations [`setup_reps`] creates on `items`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Representations {
    /// None (the latency control run).
    None,
    /// Phase 25 (item A0, decision 8): the index `items_category` (`latency --representations
    /// index`); since Phase 25b the only representation (the projection `items_p` and the mode
    /// `Both` are deleted).
    IndexOnly,
}

/// [`setup`] with `reps`.
///
/// # Panics
///
/// As [`setup`].
pub fn setup_reps(engine: &Engine, rows: i64, seed: u64, reps: Representations) -> Vec<Commit> {
    use rizzdb_core::ColumnId;
    engine
        .create_table(crate::data::items_table())
        .expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let commits = crate::data::load(engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load");
    if reps == Representations::None {
        engine.gc();
        return commits;
    }
    engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("index");
    let ts = engine.visible_ts();
    assert!(
        engine.wait_for_index(INDEX, ts, Duration::from_secs(600)),
        "index built"
    );
    engine.gc();
    commits
}
