//! The measurement runs (Phase 7 spec, "Runs", "Measurements", "Value hypotheses"). Each
//! function prints its numbers and returns them; thresholds are applied by the caller.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query, col, count_star, lit, sum};
use nexdb_core::{DataType, Timestamp, Value};
use nexdb_log::SimVfs;
use nexdb_query::{FacetPath, FacetQuery, Trace, execute, execute_traced};
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, ThreadExecutor};
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::workload::{INDEX, engine_config, setup};

/// p-th percentile (0..=100) of samples (sorted copy).
pub fn percentile(samples: &[Duration], p: f64) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    let mut s = samples.to_vec();
    s.sort();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let i = ((p / 100.0) * (s.len() - 1) as f64).round() as usize;
    s[i]
}

fn median(samples: &[Duration]) -> Duration {
    percentile(samples, 50.0)
}

/// Updates `n` distinct random rows' `value` in 1 000-row commits (updates only).
fn update_distinct(engine: &Engine, rows: i64, n: usize, rng: &mut ChaCha8Rng) {
    let mut ids: Vec<i64> = (0..rows).collect();
    ids.shuffle(rng);
    for chunk in ids[..n].chunks(1_000) {
        let mut tx = engine.begin();
        for key in chunk {
            let (rid, old) = tx
                .get_by_pk(ITEMS, &[Value::Int64(*key)])
                .expect("read")
                .expect("loaded rows exist");
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(rng.random_range(0..1_000_000));
            tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                .expect("update");
        }
        tx.commit().expect("commit");
    }
}

/// Times `a` and `b` alternately: 2 warm-up pairs, then `n` measured pairs; medians.
fn interleaved(n: usize, mut a: impl FnMut(), mut b: impl FnMut()) -> (Duration, Duration) {
    for _ in 0..2 {
        a();
        b();
    }
    let (mut ta, mut tb) = (Vec::new(), Vec::new());
    for _ in 0..n {
        let t = Instant::now();
        a();
        ta.push(t.elapsed());
        let t = Instant::now();
        b();
        tb.push(t.elapsed());
    }
    (median(&ta), median(&tb))
}

/// V3 result for one category.
#[derive(Debug, Clone)]
pub struct V3Point {
    /// Category.
    pub category: String,
    /// Share of rows, percent.
    pub selectivity: f64,
    /// Median index-path time, row lookup.
    pub index_rows: Duration,
    /// Median column-path time, row lookup.
    pub column_rows: Duration,
    /// Median index-path time, count.
    pub index_count: Duration,
    /// Median column-path time, count.
    pub column_count: Duration,
    /// The index-path lookup's trace (one `execute_traced` call outside the timing; Phase 12).
    pub index_trace: Trace,
    /// The column-path lookup's trace.
    pub column_trace: Trace,
    /// Rows of the index-path lookup result.
    pub index_result_rows: usize,
    /// Rows of the column-path lookup result.
    pub column_result_rows: usize,
    /// Median `to_rows()` of the pre-built index and column lookup results (9 calls each,
    /// after the timed pairs), for categories targeting ≤ 1 % selectivity (Phase 12,
    /// reported only: the client row-assembly cost, ADR 0021).
    pub to_rows: Option<(Duration, Duration)>,
}

impl V3Point {
    /// Lookup speedup (column / index), the official figure.
    pub fn lookup_speedup(&self) -> f64 {
        self.column_rows.as_secs_f64() / self.index_rows.as_secs_f64()
    }

    /// Count speedup (column / index).
    pub fn count_speedup(&self) -> f64 {
        self.column_count.as_secs_f64() / self.index_count.as_secs_f64()
    }

    /// Lookup speedup including `to_rows()` on both paths, if measured:
    /// `(column + to_rows_column) / (index + to_rows_index)`.
    pub fn lookup_speedup_with_rows(&self) -> Option<f64> {
        self.to_rows.map(|(ti, tc)| {
            (self.column_rows + tc).as_secs_f64() / (self.index_rows + ti).as_secs_f64()
        })
    }
}

/// Median of 9 timed `to_rows()` calls on `result` (each including dropping the rows).
fn to_rows_median(result: &nexdb_core::query::ResultSet) -> Duration {
    let samples: Vec<Duration> = (0..9)
        .map(|_| {
            let t = Instant::now();
            drop(std::hint::black_box(result.to_rows()));
            t.elapsed()
        })
        .collect();
    median(&samples)
}

/// V3: `category = c` lookups and counts, forced index vs the forced table-columns scan
/// (Phase 25b: the projection's column path is deleted).
pub fn v3(rows: i64, seed: u64) -> Vec<V3Point> {
    let engine = Engine::create(Arc::new(SimVfs::new(seed)), engine_config(None)).expect("create");
    // Checks every committed record of `setup` (Phase 10 spec, "Shadow validator"), then is
    // dropped (drained once more, unsubscribed, its state freed) before anything is timed:
    // kept alive, its full copy of the table shared the measurement window and moved the
    // 0.97 % lookup from 0.79 to 1.21 ms (bisect of 2026-11-03, b95b2a2). The 5 % update
    // phase below is therefore not shadow-validated.
    let validator = ShadowValidator::attach(&engine).expect("shadow validator");
    setup(&engine, rows, seed);
    drop(validator);
    let view = engine.read_at(engine.visible_ts()).expect("pin");
    let counts = execute(
        &view,
        &Query::table("items")
            .group_by(["category"])
            .agg(count_star())
            .force_access_path(AccessPath::TableColumns),
    )
    .expect("counts");
    #[allow(clippy::cast_precision_loss)]
    let shares: Vec<(Value, f64)> = counts
        .rows()
        .map(|r| {
            let Value::Int64(n) = r.get(1) else {
                panic!("count")
            };
            (r.get(0), n as f64 * 100.0 / rows as f64)
        })
        .collect();
    let mut points = Vec::new();
    for target in [5.0, 1.0, 0.5, 0.1] {
        let (category, selectivity) = shares
            .iter()
            .min_by(|a, b| (a.1 - target).abs().total_cmp(&(b.1 - target).abs()))
            .cloned()
            .expect("categories");
        let filter = col("category").eq(lit(category.clone()));
        let lookup = Query::table("items")
            .filter(filter.clone())
            .select(["id", "category", "value"]);
        let count = Query::table("items").filter(filter).agg(count_star());
        let forced = |q: &Query, p| q.clone().force_access_path(p);
        for q in [&lookup, &count] {
            assert_eq!(
                execute(&view, &forced(q, AccessPath::Index)),
                execute(&view, &forced(q, AccessPath::TableColumns))
            );
        }
        let (index_rows, column_rows) = interleaved(
            9,
            || {
                execute(&view, &forced(&lookup, AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(&lookup, AccessPath::TableColumns)).expect("column");
            },
        );
        let (index_count, column_count) = interleaved(
            9,
            || {
                execute(&view, &forced(&count, AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(&count, AccessPath::TableColumns)).expect("column");
            },
        );
        // Phase 12 (reported only, outside the timing): the lookup traces and result sizes,
        // then `to_rows()` on one pre-built result per path.
        let (index_result, index_trace) =
            execute_traced(&view, &forced(&lookup, AccessPath::Index)).expect("index");
        let (column_result, column_trace) =
            execute_traced(&view, &forced(&lookup, AccessPath::TableColumns)).expect("column");
        let to_rows = (target <= 1.0).then(|| {
            (
                to_rows_median(&index_result),
                to_rows_median(&column_result),
            )
        });
        let Value::Text(name) = &category else {
            panic!("text")
        };
        let p = V3Point {
            category: name.to_string(),
            selectivity,
            index_rows,
            column_rows,
            index_count,
            column_count,
            index_trace,
            column_trace,
            index_result_rows: index_result.row_count(),
            column_result_rows: column_result.row_count(),
            to_rows,
        };
        println!(
            "V3 {} ({selectivity:.3}%): lookup index {index_rows:?} / column {column_rows:?} = {:.1}x; count index {index_count:?} / column {column_count:?} = {:.1}x",
            p.category,
            p.lookup_speedup(),
            p.count_speedup(),
        );
        println!(
            "V3 {} lookup: {} / {} result rows (index / column); traces index moved {} gathered {}, column moved {} gathered {}",
            p.category,
            p.index_result_rows,
            p.column_result_rows,
            index_trace.moved_columns,
            index_trace.gathered_columns,
            column_trace.moved_columns,
            column_trace.gathered_columns,
        );
        if let (Some((ti, tc)), Some(with)) = (p.to_rows, p.lookup_speedup_with_rows()) {
            println!(
                "V3 {} to_rows: index {ti:?} / column {tc:?}; lookup with to_rows {:?} / {:?} = {with:.1}x",
                p.category,
                index_rows + ti,
                column_rows + tc,
            );
        }
        points.push(p);
    }
    let stat = |f: fn(&nexdb_txn::IndexStats) -> &AtomicUsize| {
        f(engine.index_stats()).load(Ordering::Relaxed)
    };
    println!(
        "V3 index candidates {}, rechecked {} (dirty set), store fetches {}",
        stat(|s| &s.candidates),
        stat(|s| &s.rechecked),
        stat(|s| &s.store_fetches),
    );
    drop(view);
    // Reported only (Phase 7c spec, exit criterion 6): the ~1 % category after 5 % of rows
    // were updated and pumped (dirty set non-empty), then after a GC.
    let (category, _) = shares
        .iter()
        .min_by(|a, b| (a.1 - 1.0).abs().total_cmp(&(b.1 - 1.0).abs()))
        .cloned()
        .expect("categories");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (rows / 20) as usize;
    update_distinct(&engine, rows, n, &mut ChaCha8Rng::seed_from_u64(seed + 7));
    let ts = engine.visible_ts();
    assert!(engine.wait_for_index(INDEX, ts, Duration::from_secs(600)));
    let lookup = Query::table("items")
        .filter(col("category").eq(lit(category)))
        .select(["id", "category", "value"]);
    for phase in ["dirty", "after gc"] {
        if phase == "after gc" {
            engine.gc();
        }
        let view = engine.read_at(engine.visible_ts()).expect("pin");
        let forced = |p| lookup.clone().force_access_path(p);
        assert_eq!(
            execute(&view, &forced(AccessPath::Index)),
            execute(&view, &forced(AccessPath::TableColumns))
        );
        let (before_c, before_r) = (stat(|s| &s.candidates), stat(|s| &s.rechecked));
        let (index, column) = interleaved(
            9,
            || {
                execute(&view, &forced(AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(AccessPath::TableColumns)).expect("column");
            },
        );
        let (c, r) = (
            stat(|s| &s.candidates) - before_c,
            stat(|s| &s.rechecked) - before_r,
        );
        println!(
            "V3 1 % lookup, 5 % rows updated, {phase}: index {index:?} / column {column:?} = {:.1}x; rechecked {r} of {c} candidates",
            column.as_secs_f64() / index.as_secs_f64(),
        );
    }
    points
}

/// Growth of `lag` over `window`: the least-squares slope of lag (s) against `at` (s), times
/// the window. Zero for fewer than two samples.
pub fn growth(at: &[Duration], lag: &[Duration], window: Duration) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let n = at.len() as f64;
    if at.len() < 2 {
        return 0.0;
    }
    let x: Vec<f64> = at.iter().map(Duration::as_secs_f64).collect();
    let y: Vec<f64> = lag.iter().map(Duration::as_secs_f64).collect();
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let sxy: f64 = x.iter().zip(&y).map(|(a, b)| (a - mx) * (b - my)).sum();
    let sxx: f64 = x.iter().map(|a| (a - mx) * (a - mx)).sum();
    if sxx == 0.0 {
        return 0.0;
    }
    sxy / sxx * window.as_secs_f64()
}

/// V2 outcome at one rate.
#[derive(Debug, Clone)]
pub struct V2Result {
    /// Target updated rows per second.
    pub target_rows_per_s: f64,
    /// Achieved committed updated rows per second.
    pub achieved_rows_per_s: f64,
    /// p50 / p99 / max index lag (Phase 25b: the projection's lag is deleted).
    pub index_lag: [Duration; 3],
    /// Mean index lag in the first and last third of the window, reported only.
    pub thirds: [Duration; 2],
    /// Index lag growth over the window from a least-squares fit of lag against time, in
    /// seconds.
    pub growth: f64,
    /// Disconnect resets during the window.
    pub disconnects: usize,
}

impl V2Result {
    /// Sustained: ≥ 95 % of the target, no disconnect, and lag not growing: the fitted growth
    /// over the window is at most 10 ms.
    pub fn sustained(&self) -> bool {
        self.achieved_rows_per_s >= 0.95 * self.target_rows_per_s
            && self.disconnects == 0
            && self.growth <= 0.010
    }
}

/// V2: lag of `complete_through` behind publication at `rate` updated rows/s (100 rows per
/// commit), for `window`, with GC every 100 ms (Phase 25b: the index's lag; the projection
/// and its compactions are deleted).
pub fn v2(engine: &Engine, rows: i64, rate: f64, window: Duration, seed: u64) -> V2Result {
    // Drain the backlog of a previous run, so lag is measured from this window's commits only.
    let drain = Duration::from_secs(600);
    assert!(engine.wait_for_index(INDEX, engine.visible_ts(), drain));
    std::thread::sleep(Duration::from_secs(1));
    // Checks this window's commits (Phase 10 spec, "Shadow validator"), drained by the control
    // thread every 100 ms like the workload and latency runs.
    let mut validator = ShadowValidator::attach(engine).expect("shadow validator");
    let published: Mutex<VecDeque<(Timestamp, Instant)>> = Mutex::new(VecDeque::new());
    let done = AtomicBool::new(false);
    let committed_rows = AtomicUsize::new(0);
    let disconnects_before = engine.index_stats().disconnects.load(Ordering::Relaxed)
        + engine.sync_stats().disconnects.load(Ordering::Relaxed) as usize;
    let samples: Mutex<Vec<(Duration, Duration)>> = Mutex::new(Vec::new());
    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let interval = Duration::from_secs_f64(100.0 / rate);
            let mut intended = Instant::now();
            while started.elapsed() < window {
                intended += interval;
                if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                let mut tx = engine.begin();
                let mut n = 0;
                for _ in 0..100 {
                    let key = rng.random_range(0..rows);
                    if let Some((rid, old)) =
                        tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read")
                    {
                        let mut values = old.values().to_vec();
                        values[2] = Value::Int64(rng.random_range(0..1_000_000));
                        tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                            .expect("update");
                        n += 1;
                    }
                }
                if let Ok(Some(ts)) = tx.commit() {
                    published
                        .lock()
                        .expect("published")
                        .push_back((ts, Instant::now()));
                    committed_rows.fetch_add(n, Ordering::Relaxed);
                }
            }
            done.store(true, Ordering::Release);
        });
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                validator.drain();
                engine.gc();
            }
        });
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
                let now = Instant::now();
                let visible = engine.visible_ts();
                let lag = |upper: Option<Timestamp>| -> Duration {
                    let upper = upper.unwrap_or(Timestamp::ZERO);
                    if upper >= visible {
                        return Duration::ZERO;
                    }
                    let p = published.lock().expect("published");
                    p.iter()
                        .find(|(ts, _)| *ts > upper)
                        .map_or(Duration::ZERO, |(_, at)| now.saturating_duration_since(*at))
                };
                let il = lag(engine.index_coverage(INDEX).map(|c| c.upper));
                samples.lock().expect("samples").push((now - started, il));
            }
        });
    });
    let samples = samples.into_inner().expect("samples");
    let at: Vec<Duration> = samples.iter().map(|s| s.0).collect();
    let i: Vec<Duration> = samples.iter().map(|s| s.1).collect();
    let stats = |v: &[Duration]| {
        [
            percentile(v, 50.0),
            percentile(v, 99.0),
            v.iter().max().copied().unwrap_or_default(),
        ]
    };
    let third = |v: &[Duration], last: bool| -> Duration {
        let n = v.len() / 3;
        let part = if last { &v[v.len() - n..] } else { &v[..n] };
        if part.is_empty() {
            return Duration::ZERO;
        }
        part.iter().sum::<Duration>() / u32::try_from(part.len()).expect("fits")
    };
    #[allow(clippy::cast_precision_loss)]
    let achieved = committed_rows.load(Ordering::Relaxed) as f64 / window.as_secs_f64();
    let r = V2Result {
        target_rows_per_s: rate,
        achieved_rows_per_s: achieved,
        index_lag: stats(&i),
        thirds: [third(&i, false), third(&i, true)],
        growth: growth(&at, &i, window),
        disconnects: engine.index_stats().disconnects.load(Ordering::Relaxed)
            + engine.sync_stats().disconnects.load(Ordering::Relaxed) as usize
            - disconnects_before,
    };
    println!(
        "V2 target {rate} rows/s: achieved {achieved:.0}, index lag p50/p99/max {:?}, thirds {:?}, growth {:?} s, disconnects {}, sustained {}",
        r.index_lag,
        r.thirds,
        r.growth,
        r.disconnects,
        r.sustained()
    );
    r
}

/// A loaded 1M-row engine with a maintenance thread, for V2 and the latency run.
pub fn background_engine(rows: i64, seed: u64) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    background_engine_with(rows, seed, true)
}

/// [`background_engine`] with lock statistics on or off (Phase 8 overhead check).
pub fn background_engine_with(
    rows: i64,
    seed: u64,
    lock_stats: bool,
) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    background_engine_opts(rows, seed, lock_stats, true)
}

/// [`background_engine_with`], with or without the index.
pub fn background_engine_opts(
    rows: i64,
    seed: u64,
    lock_stats: bool,
    representations: bool,
) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    background_engine_for(
        rows,
        seed,
        lock_stats,
        representations,
        &LatencyOptions::default(),
    )
}

/// [`background_engine_opts`] with the storage and WAL segment size of `opts`.
pub fn background_engine_for(
    rows: i64,
    seed: u64,
    lock_stats: bool,
    representations: bool,
    opts: &LatencyOptions,
) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    background_engine_reps(
        rows,
        seed,
        lock_stats,
        if representations {
            crate::workload::Representations::IndexOnly
        } else {
            crate::workload::Representations::None
        },
        opts,
    )
}

/// [`background_engine_for`] with the representations `reps` (Phase 25 item A0).
pub fn background_engine_reps(
    rows: i64,
    seed: u64,
    lock_stats: bool,
    reps: crate::workload::Representations,
    opts: &LatencyOptions,
) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    let executor = ThreadExecutor::new();
    let vfs = Arc::new(SimVfs::new(seed));
    let mut config = nexdb_txn::EngineConfig {
        lock_stats,
        row_storage: opts.storage,
        ..engine_config(Some(executor.clone()))
    };
    if let Some(size) = opts.segment_size {
        config.durable.segment_size = size;
    }
    let engine = Engine::create(vfs.clone(), config).expect("create");
    crate::workload::setup_reps(&engine, rows, seed, reps);
    (engine, executor, vfs)
}

/// Which latency run (Phase 10 spec, latency run; Phase 11 spec, "Latency run").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LatencyMode {
    /// The standard run: the index, a checkpoint every 10 s, GC every 100 ms. Phase 25b (ADR
    /// 0035, decision 15(a)): no projection `items_p`, so the same run as `IndexOnly`.
    Standard,
    /// `--maintenance heavy`: additionally 10 % of updates on 100 hot rows, and read-only pins
    /// rolled every second and kept 20 s (with 12 000 rows updated under the first one before
    /// the run) so the index's dirty set stays above 10 000 rows while GC's prune passes run
    /// every 100 ms (Phase 25b: the forced projection rewrites and compactions are deleted).
    Heavy,
    /// The control run: no index (readers do point reads only), to attribute the
    /// commit-latency delta of the synchronous representation.
    Control,
    /// Phase 25 (item A0, decision 8; `--representations index`): the standard run with the
    /// index and no projection: the readers' share of the projection's column aggregate is a
    /// point read, as in the control run; the index facet counts stay. The gated latency run
    /// of Phases 25a and 25b, the same in pre and post; since Phase 25b equal to `Standard`.
    IndexOnly,
}

/// Storage and WAL settings of a latency run (Phase 13b items 2a and 8).
#[derive(Clone, Copy, Debug)]
pub struct LatencyOptions {
    /// The table's storage (`--storage`; default the reference authority, the Phase 10 and 11
    /// harness).
    pub storage: nexdb_txn::RowStorage,
    /// The WAL segment size (`--segment-size`; default the bench's 4 MiB, lowered by the LSM
    /// cap if larger).
    pub segment_size: Option<u64>,
    /// Seconds between the harness's explicit checkpoints (`--checkpoint-seconds`; default 10,
    /// the Phase 10 workload; 0: none, only the engine's own checkpoint task by WAL volume).
    pub checkpoint_every: Duration,
    /// LSM only (`--l0-phase K`): after the setup's settle, `K` rounds of a mixed batch (200
    /// inserts, 100 deletes, 700 updates) each followed by a flushing checkpoint and a settle,
    /// so the window starts at another point of the level-0 cycle (code review of work item 9,
    /// M3: with `K = 0` every run starts with three level-0 runs per tree).
    pub l0_phase: usize,
    /// Phase 26 (item 26a/0, exit 4's equal work): `--commits N` ends the window after exactly
    /// `N` committed write transactions instead of after the window's duration.
    pub commits: Option<usize>,
    /// Phase 26 (finding M1): `--checkpoint-commits N`, a harness checkpoint after every `N`
    /// committed transactions instead of every `checkpoint_every`; the window's due ones are
    /// caught up before the window closes, so a run of `C` commits runs `C / N` of them.
    pub checkpoint_commits: Option<usize>,
    /// Phase 26 (finding M1): `--gc-commits N`, an `Engine::gc` round after every `N`
    /// committed transactions instead of every 100 ms (caught up like the checkpoints).
    pub gc_commits: Option<usize>,
}

impl Default for LatencyOptions {
    fn default() -> Self {
        Self {
            storage: nexdb_txn::RowStorage::Reference,
            segment_size: None,
            checkpoint_every: Duration::from_secs(10),
            l0_phase: 0,
            commits: None,
            checkpoint_commits: None,
            gc_commits: None,
        }
    }
}

/// Bytes written per source (Phase 26 item 26a/0; exit 4's "bytes per source"): a snapshot of
/// the counters, or (from [`ByteSources::since`]) the bytes between two snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteSources {
    /// WAL segments (`wal-*`).
    pub wal: u64,
    /// Run bytes flushes installed.
    pub flush: u64,
    /// Run bytes compactions installed, per kind: merge, trivial move (0), GC rewrite,
    /// push-down, intra-L0 merge (Phase 26 item 26a/4).
    pub merge_by_kind: [u64; 5],
    /// Every `.run` file's appended bytes (flushes and compactions, installed or not).
    pub run: u64,
    /// System files (`.sys`: checkpoints' catalog and history).
    pub sys: u64,
    /// Persisted index files (`.idx`).
    pub idx: u64,
    /// Full-state table files (`.tbl`; reference tables only).
    pub tbl: u64,
    /// Manifests (`MANIFEST-*`).
    pub manifest: u64,
}

impl ByteSources {
    /// The counters now.
    pub fn take(engine: &Engine, vfs: &SimVfs) -> Self {
        let s = engine.lsm_stats();
        Self {
            wal: vfs.appended_bytes("wal-"),
            flush: s.flush_bytes,
            merge_by_kind: s.compaction_bytes_by_kind,
            run: vfs.appended_bytes_ending(".run"),
            sys: vfs.appended_bytes_ending(".sys"),
            idx: vfs.appended_bytes_ending(".idx"),
            tbl: vfs.appended_bytes_ending(".tbl"),
            manifest: vfs.appended_bytes("MANIFEST-"),
        }
    }

    /// The bytes written since `before`.
    #[must_use]
    pub fn since(&self, before: &Self) -> Self {
        Self {
            wal: self.wal - before.wal,
            flush: self.flush - before.flush,
            merge_by_kind: std::array::from_fn(|i| self.merge_by_kind[i] - before.merge_by_kind[i]),
            run: self.run - before.run,
            sys: self.sys - before.sys,
            idx: self.idx - before.idx,
            tbl: self.tbl - before.tbl,
            manifest: self.manifest - before.manifest,
        }
    }
}

/// One sample of level 0 during a latency run (Phase 26 item 26a/0: "L0's run count and bytes
/// over time").
#[derive(Clone, Copy, Default)]
pub struct Level0Sample {
    /// Seconds since the window started.
    pub second: u64,
    /// Transactions committed so far in the window.
    pub commits: usize,
    /// Level-0 runs of the row tree and of the key tree.
    pub runs: [usize; 2],
    /// Level-0 bytes of the row tree and of the key tree.
    pub bytes: [u64; 2],
}

impl std::fmt::Debug for Level0Sample {
    /// One line: `t=10s commits=9876 rows 3 runs 123456 B keys 3 runs 34567 B`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "t={}s commits={} rows {} runs {} B keys {} runs {} B",
            self.second, self.commits, self.runs[0], self.bytes[0], self.runs[1], self.bytes[1]
        )
    }
}

/// One measurement window's longest commit-section hold (Phase 13b item 2a), in µs.
#[derive(Clone, Default)]
pub struct AnatomyLine {
    /// The window (seconds since the measurement started).
    pub second: u64,
    /// What held the section.
    pub kind: nexdb_txn::anatomy::SectionKind,
    /// The hold, µs.
    pub total_us: u64,
    /// Per pipeline phase (`validate`, `wal_append`, `wal_sync`, `record`, `authority`,
    /// `sync_apply`, `subscription`, `publication`), µs.
    pub phases_us: [u64; nexdb_txn::anatomy::PHASES],
    /// The part no phase accounts for, µs.
    pub unmarked_us: u64,
    /// Whether its WAL write rolled over to a new segment.
    pub rollover: bool,
    /// The window's longest `SimVfs` mutex hold (from its acquisition, the wait excluded): µs,
    /// operation, file, file length.
    pub simvfs: (u64, &'static str, String, usize),
    /// The window's longest wait for the `SimVfs` mutex: µs, waiting operation, file.
    pub simvfs_wait: (u64, &'static str, String),
}

impl std::fmt::Debug for AnatomyLine {
    /// One line: `t=12s Commit 16843us [validate 3 wal_append 16790 ...] unmarked 1 rollover
    /// simvfs 16801us sync_data 0000000042.tbl len 104857600 wait 16790us append wal-…log`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: [&str; nexdb_txn::anatomy::PHASES] = [
            "validate",
            "wal_append",
            "wal_sync",
            "record",
            "authority",
            "sync_apply",
            "subscription",
            "publication",
            "sequence",
            "durable_wait",
            "publish",
        ];
        write!(
            f,
            "t={}s {:?} {}us [",
            self.second, self.kind, self.total_us
        )?;
        for (i, (name, v)) in NAMES.iter().zip(self.phases_us).enumerate() {
            write!(f, "{}{name} {v}", if i == 0 { "" } else { " " })?;
        }
        write!(f, "] unmarked {}", self.unmarked_us)?;
        if self.rollover {
            write!(f, " rollover")?;
        }
        let (d, op, file, len) = &self.simvfs;
        write!(f, " | simvfs {d}us {op} {file} len {len}")?;
        let (d, op, file) = &self.simvfs_wait;
        write!(f, " wait {d}us {op} {file}")
    }
}

/// The commit-section anatomy of a latency run (Phase 13b item 2a).
#[derive(Debug, Default)]
pub struct AnatomyReport {
    /// Measurement windows (1 s each).
    pub windows: usize,
    /// The ten windows with the longest holds, longest first.
    pub top: Vec<AnatomyLine>,
    /// Per pipeline phase, its longest duration in any hold of the run, µs.
    pub phase_max_us: [u64; nexdb_txn::anatomy::PHASES],
    /// Per section kind (`Commit`, `Ddl`, `Maintenance`, `Checkpoint`, `Other`, `Seal`), the
    /// longest hold, µs.
    pub kind_max_us: [u64; 6],
    /// Windows whose longest hold is at least 1 ms, by the hold's largest part (a phase of a
    /// commit, else the kind).
    pub dominant: BTreeMap<String, usize>,
    /// Of the windows whose longest hold is at least 1 ms (`[3]`): those whose longest
    /// `SimVfs` hold (the wait for the mutex excluded, so a commit's WAL append that only
    /// waited does not count; code review of items 2a, 2b and 8, H1) is at least half of it
    /// (`[0]`), of these the ones whose `SimVfs` hold was not on a WAL segment, so another
    /// operation than the commit's own WAL write (`[1]`), and those whose longest `SimVfs`
    /// wait is at least half of it (`[2]`).
    pub simvfs_overlap: [usize; 4],
    /// The longest `SimVfs` holds of the run by operation and file kind (`wal`, `run`, `tbl`,
    /// `manifest`, ...): (count of windows where it was the window's longest, longest µs).
    pub simvfs_by_op: BTreeMap<String, (usize, u64)>,
}

fn file_kind(name: &str) -> &'static str {
    if name.starts_with("wal-") {
        "wal"
    } else if name.starts_with("MANIFEST") {
        "manifest"
    } else if name.ends_with(".run") {
        "run"
    } else if name.ends_with(".tbl") {
        "tbl"
    } else if name.ends_with(".sys") {
        "sys"
    } else if name.ends_with(".idx") {
        "idx" // a persisted index (Phase 14)
    } else if name.is_empty() {
        "dir"
    } else {
        "other"
    }
}

fn us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

impl AnatomyReport {
    fn from_windows(
        windows: Vec<(u64, nexdb_txn::anatomy::AnatomyWindow, nexdb_log::SimHolds)>,
    ) -> Self {
        use nexdb_txn::anatomy::{CommitPhase, SectionKind};
        let mut out = AnatomyReport {
            windows: windows.len(),
            ..AnatomyReport::default()
        };
        let mut lines = Vec::new();
        for (second, w, nexdb_log::SimHolds { hold: sim, wait }) in windows {
            for (m, d) in out.phase_max_us.iter_mut().zip(w.phase_max) {
                *m = (*m).max(us(d));
            }
            for (m, d) in out.kind_max_us.iter_mut().zip(w.kind_max) {
                *m = (*m).max(us(d));
            }
            let Some(a) = w.longest else { continue };
            let line = AnatomyLine {
                second,
                kind: a.kind,
                total_us: us(a.total),
                phases_us: a.phases.map(us),
                unmarked_us: us(a.unmarked()),
                rollover: a.rollover,
                simvfs: (us(sim.duration), sim.op, sim.file.clone(), sim.len),
                simvfs_wait: (us(wait.duration), wait.op, wait.file.clone()),
            };
            if a.total >= Duration::from_millis(1) {
                let part = if a.kind == SectionKind::Commit {
                    let (i, _) = a
                        .phases
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, d)| **d)
                        .expect("phases");
                    format!("Commit/{:?}", CommitPhase::ALL[i])
                } else {
                    format!("{:?}", a.kind)
                };
                *out.dominant.entry(part).or_default() += 1;
                out.simvfs_overlap[3] += 1;
                if sim.duration * 2 >= a.total {
                    out.simvfs_overlap[0] += 1;
                    if file_kind(&sim.file) != "wal" {
                        out.simvfs_overlap[1] += 1;
                    }
                }
                if wait.duration * 2 >= a.total {
                    out.simvfs_overlap[2] += 1;
                }
            }
            if sim.duration > Duration::ZERO {
                let e = out
                    .simvfs_by_op
                    .entry(format!("{} {}", sim.op, file_kind(&sim.file)))
                    .or_default();
                e.0 += 1;
                e.1 = e.1.max(us(sim.duration));
            }
            lines.push(line);
        }
        lines.sort_by_key(|l| std::cmp::Reverse(l.total_us));
        lines.truncate(10);
        out.top = lines;
        out
    }
}

/// The synchronous framework's figures over the latency run (Phase 11 spec, "Latency run").
#[derive(Debug, Default)]
pub struct SyncLine {
    /// Synchronous apply cost of the index under the commit section, ns per mutation (lock
    /// statistics only; Phase 25b: the projection's half is deleted).
    pub apply_ns_per_mutation: f64,
    /// Synchronous index applies during the run.
    pub applies: u64,
    /// Index `PMap` nodes and bitmap containers copied per applied commit.
    pub index_copies_per_commit: [f64; 2],
    /// Handover attaches and attach retries since start; most records one attach applied.
    pub attaches: [u64; 3],
    /// Forced attaches, most mutations one applied, restarts over the 4 N cap.
    pub forced_attaches: [u64; 3],
    /// Index prune installs, codes handled, containers copied (≤ 8 KiB each), nodes copied.
    pub prune_installs: [u64; 4],
    /// Most codes and most containers one prune install handled.
    pub max_prune_install: [u64; 2],
    /// Committers that waited for a maintenance install (maintenance priority).
    pub priority_waits: u64,
    /// Disconnects of synchronous representations (expected 0).
    pub disconnects: u64,
    /// Committers' commit-mutex waits: p50 / p99 / p99.9 (bucket upper bounds) and count.
    pub commit_wait: ([Duration; 3], u64),
    /// The committer waits that overlapped a maintenance install's section: p50 / p99 /
    /// p99.9 among them and their count.
    pub maintenance_wait: ([Duration; 3], u64),
    /// The p99 / p99.9 of all committer waits when only waits overlapping a maintenance
    /// install count (the others as zero): the tail share maintenance installs cause.
    pub attributable_wait: [Duration; 2],
}

/// The upper bound of the bucket holding quantile `q` of a log2 µs histogram.
fn histogram_quantile(h: &[u64], q: f64) -> Duration {
    let count: u64 = h.iter().sum();
    if count == 0 {
        return Duration::ZERO;
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let rank = ((count as f64 * q).ceil() as u64).max(1);
    let mut seen = 0;
    for (i, n) in h.iter().enumerate() {
        seen += n;
        if seen >= rank {
            return if i == 0 {
                Duration::from_micros(1)
            } else {
                Duration::from_micros(1u64 << i)
            };
        }
    }
    Duration::from_micros(1u64 << (h.len() - 1))
}

/// A snapshot of the counters [`SyncLine`] reports as deltas.
struct SyncCounters {
    applies: u64,
    mutations: u64,
    nanos: u64,
    index: [usize; 3],
    prune: [u64; 4],
    priority_waits: u64,
    disconnects: u64,
    commit_waits: [u64; nexdb_txn::locks::BUCKETS],
    maintenance_waits: [u64; nexdb_txn::locks::BUCKETS],
}

impl SyncCounters {
    fn take(engine: &Engine) -> Self {
        let s = engine.sync_stats();
        let i = engine.index_stats();
        let l = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let u = |a: &AtomicUsize| a.load(Ordering::Relaxed);
        Self {
            applies: l(&s.applies),
            mutations: l(&s.apply_mutations),
            nanos: l(&s.apply_nanos),
            index: [
                u(&i.apply_commits),
                u(&i.apply_nodes),
                u(&i.apply_containers),
            ],
            prune: [
                l(&s.prune_installs),
                l(&s.prune_codes),
                l(&s.prune_containers),
                l(&s.prune_nodes),
            ],
            priority_waits: l(&s.priority_waits),
            disconnects: l(&s.disconnects),
            commit_waits: s.commit_waits.counts(),
            maintenance_waits: s.maintenance_waits.counts(),
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn line_since(&self, before: &Self, engine: &Engine) -> SyncLine {
        let s = engine.sync_stats();
        let l = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let applies = self.applies - before.applies;
        let mutations = self.mutations - before.mutations;
        let nanos = self.nanos - before.nanos;
        let per = |n: u64, d: u64| if d == 0 { 0.0 } else { n as f64 / d as f64 };
        let index_commits = (self.index[0] - before.index[0]) as f64;
        let per_commit = |k: usize| {
            if index_commits == 0.0 {
                0.0
            } else {
                (self.index[k] - before.index[k]) as f64 / index_commits
            }
        };
        let commit_waits: Vec<u64> = self
            .commit_waits
            .iter()
            .zip(&before.commit_waits)
            .map(|(a, b)| a - b)
            .collect();
        let maintenance_waits: Vec<u64> = self
            .maintenance_waits
            .iter()
            .zip(&before.maintenance_waits)
            .map(|(a, b)| a - b)
            .collect();
        let all: u64 = commit_waits.iter().sum();
        let attributed: u64 = maintenance_waits.iter().sum();
        // All waits, with the non-attributable ones counted in bucket 0.
        let mut attributable = maintenance_waits.clone();
        attributable[0] += all - attributed;
        let q3 = |h: &[u64]| {
            [
                histogram_quantile(h, 0.5),
                histogram_quantile(h, 0.99),
                histogram_quantile(h, 0.999),
            ]
        };
        SyncLine {
            apply_ns_per_mutation: per(nanos, mutations),
            applies,
            index_copies_per_commit: [per_commit(1), per_commit(2)],
            attaches: [
                l(&s.attaches),
                l(&s.attach_retries),
                l(&s.max_attach_records),
            ],
            forced_attaches: [
                l(&s.forced_attaches),
                l(&s.max_forced_attach_mutations),
                l(&s.attach_overflows),
            ],
            prune_installs: std::array::from_fn(|k| self.prune[k] - before.prune[k]),
            max_prune_install: [l(&s.max_prune_install), l(&s.max_prune_containers)],
            priority_waits: self.priority_waits - before.priority_waits,
            disconnects: self.disconnects - before.disconnects,
            commit_wait: (q3(&commit_waits), all),
            maintenance_wait: (q3(&maintenance_waits), attributed),
            attributable_wait: [
                histogram_quantile(&attributable, 0.99),
                histogram_quantile(&attributable, 0.999),
            ],
        }
    }
}

/// Latency-run results.
#[derive(Debug, Default)]
pub struct Latencies {
    /// Per operation: p50, p95, p99, count.
    pub ops: BTreeMap<&'static str, ([Duration; 3], usize)>,
    /// Per forced-path operation: executions refused with `NotCovered` (not in `ops`; target
    /// 0 since Phase 11).
    pub not_covered: BTreeMap<&'static str, usize>,
    /// Reader snapshot lifetimes p50 / p99.
    pub pins: [Duration; 2],
    /// Row-store versions: max and p99 of samples.
    pub version_backlog: [usize; 2],
    /// WAL bytes / logical bytes, and (WAL + checkpoint + manifest) / logical bytes, with a
    /// checkpoint every 10 s.
    pub write_amplification: [f64; 2],
    /// LSM tables only (Phase 13b work item 9, exit criterion 11): the second figure of
    /// `write_amplification` plus the work the window left owed, over the same logical bytes:
    /// the bytes written after the window by a flushing checkpoint, a level-0 drain of both
    /// trees and the storage settling until nothing is due (an upper bound: the window started
    /// with level 0 settled, not drained). `None` for the reference authority.
    pub write_amplification_with_debt: Option<f64>,
    /// Run bytes the debt step wrote: the row tree's and both trees' (Phase 15 criterion 7
    /// reports the split). `None` for the reference authority.
    pub debt_run_bytes: Option<[u64; 2]>,
    /// Bytes of persisted representation files (Phase 14: index `.idx`; Phase 25b: no
    /// segment files) that installs first referenced in the window, part of
    /// `write_amplification[1]`'s checkpoint bytes (`CheckpointStats::index_bytes`), and the
    /// same including the debt step (LSM tables only; equal to the window's otherwise).
    pub representation_file_bytes: [u64; 2],
    /// Committed transactions per second.
    pub commits_per_s: f64,
    /// Per lock class, recorded during the run only (ADR 0019; empty with lock statistics
    /// off).
    pub locks: Vec<LockLine>,
    /// Single-row commit latency (Phase 10 spec): duration of the `commit()` call of
    /// transactions with one mutation, p50 / p99 / p99.9, and the count.
    pub single_row_commit: ([Duration; 3], usize),
    /// Single-row `commit()` p50 / p99 / p99.9 and count, for calls that overlapped a
    /// maintenance episode (an index prune pass installing) and for the others.
    pub single_row_commit_windows: [([Duration; 3], usize); 2],
    /// Index lag behind `visible_ts` in commits, sampled every 10 ms: p50 / p99 / max, with
    /// the sample count (Phase 25b: the split by a projection compaction in progress, F4, is
    /// deleted).
    pub index_lag: ([u64; 3], usize),
    /// The index's dirty set D, sampled every 10 ms: p50 / p99 / max rows.
    pub dirty_rows: [u64; 3],
    /// Dirty candidates rechecked against the row store per answered index query.
    pub rechecks_per_index_query: f64,
    /// The synchronous framework's figures (Phase 11).
    pub sync: SyncLine,
    /// The table's storage.
    pub storage: String,
    /// The WAL segment size in use (Phase 13b review 13b-2.6: runs are compared only at equal
    /// sizes).
    pub segment_size: u64,
    /// The commit-section anatomy (Phase 13b item 2a; empty with lock statistics off).
    pub anatomy: AnatomyReport,
    /// LSM storage figures during the run (`None` for the reference authority).
    pub lsm: Option<LsmLine>,
    /// Phase 26 (item 26a/0): write transactions committed in the window (with `--commits N`
    /// exactly `N`).
    pub commits: usize,
    /// Phase 26 (finding M1): the harness's checkpoints and `Engine::gc` rounds in the window
    /// (equal counts are part of exit 4's equal-work protocol).
    pub harness_checkpoints_gc: [u64; 2],
    /// Phase 26 (item 26a/0): bytes per source written in the window.
    pub window_bytes: ByteSources,
    /// Phase 26 (item 26a/0): bytes per source written by the debt step (LSM tables only).
    pub debt_bytes: Option<ByteSources>,
    /// Phase 26 (finding M2): exit 4's statistic `r`, `write_amplification_with_debt ÷
    /// write_amplification[0]` (LSM tables only).
    pub with_debt_over_wal: Option<f64>,
    /// Phase 26 (item 26a/0): level 0 every 10 s of the window (LSM tables only).
    pub level0: Vec<Level0Sample>,
    /// Of `level0`, the most runs in one tree and the most bytes in one tree.
    pub level0_max: (usize, u64),
    /// Phase 26 (exit 11, decision log row 33(d)): at the window's end, open handles of run
    /// files (`SimVfs`), the runs the published roots name, and the handles per million loaded
    /// rows.
    pub open_run_handles: (usize, usize, f64),
}

/// LSM storage figures of a latency run (Phase 13b item 8), deltas over the measurement
/// window unless stated.
#[derive(Debug, Default)]
pub struct LsmLine {
    /// Flushes and compactions installed, memtable run merges.
    pub flushes_compactions_merges: [u64; 3],
    /// Bytes written to runs by flushes and by compactions.
    pub run_bytes_written: [u64; 2],
    /// Of `run_bytes_written`, the row tree's bytes (the rest are the key tree's).
    pub row_tree_bytes: u64,
    /// Run bytes written per WAL byte appended (exit criterion 9's write amplification).
    pub run_bytes_per_wal_byte: f64,
    /// Stalled commits, stall timeouts, stall p99 / max bucket upper bound.
    pub stalls: (u64, u64, Duration, Duration),
    /// Phase 26 (round 3 L1): the total stall time.
    pub stall_time: Duration,
    /// Help calls, helper checkpoints (no executor in this run: expected 0).
    pub help: [u64; 2],
    /// Non-WAL `Vfs` operations inside the commit section (release builds count them;
    /// expected 0).
    pub section_io: u64,
    /// WAL-retention (Phase 26: the age rule's place) and budget freezes, task checkpoints.
    pub freezes_checkpoints: [u64; 3],
    /// At the end: runs per level of the row tree and of the key tree, run metadata bytes, run
    /// file bytes, memtable bytes.
    pub shape: ([usize; 7], [usize; 7], usize, u64, usize),
    /// Block cache hits, misses, filter probes, filter negatives, filter false positives
    /// (deltas).
    pub cache: [u64; 5],
    /// Compactions per kind (merge, trivial move, GC rewrite, push-down, intra-L0 merge) and
    /// bytes written per input level (deltas).
    pub compactions_by_kind: [u64; 5],
    /// See `compactions_by_kind`.
    pub compaction_bytes_by_level: [u64; 7],
}

impl LsmLine {
    fn since(
        before: &nexdb_txn::LsmStats,
        before_cache: [u64; 5],
        engine: &Engine,
        wal_bytes: u64,
    ) -> Self {
        let a = engine.lsm_stats();
        let c = engine.lsm_cache_stats();
        let cache = [
            c.hits,
            c.misses,
            c.filter_probes,
            c.filter_negatives,
            c.filter_false_positives,
        ];
        let mut stall = a.stall_histogram;
        for (x, b) in stall.iter_mut().zip(before.stall_histogram) {
            *x -= b;
        }
        let max_bucket = stall
            .iter()
            .rposition(|n| *n > 0)
            .map_or(Duration::ZERO, |i| Duration::from_micros(1u64 << i));
        let status = engine.lsm_status(ITEMS).unwrap_or_default();
        let written = [
            a.flush_bytes - before.flush_bytes,
            a.compaction_bytes - before.compaction_bytes,
        ];
        #[allow(clippy::cast_precision_loss)]
        let per_wal = (written[0] + written[1]) as f64 / wal_bytes.max(1) as f64;
        Self {
            flushes_compactions_merges: [
                a.flushes - before.flushes,
                a.compactions - before.compactions,
                a.run_merges - before.run_merges,
            ],
            run_bytes_written: written,
            row_tree_bytes: a.row_tree_bytes - before.row_tree_bytes,
            run_bytes_per_wal_byte: per_wal,
            stalls: (
                a.stalls - before.stalls,
                a.stall_timeouts - before.stall_timeouts,
                histogram_quantile(&stall, 0.99),
                max_bucket,
            ),
            stall_time: Duration::from_nanos(a.stall_nanos - before.stall_nanos),
            help: [
                a.help_calls - before.help_calls,
                a.help_checkpoints - before.help_checkpoints,
            ],
            section_io: a.section_io,
            freezes_checkpoints: [
                a.wal_retention_freezes - before.wal_retention_freezes,
                a.budget_freezes - before.budget_freezes,
                a.task_checkpoints - before.task_checkpoints,
            ],
            shape: (
                status.row_runs,
                status.key_runs,
                status.metadata_bytes,
                status.run_bytes,
                status.memtable_bytes,
            ),
            cache: std::array::from_fn(|i| cache[i] - before_cache[i]),
            compactions_by_kind: std::array::from_fn(|i| {
                a.compactions_by_kind[i] - before.compactions_by_kind[i]
            }),
            compaction_bytes_by_level: std::array::from_fn(|i| {
                a.compaction_bytes_by_level[i] - before.compaction_bytes_by_level[i]
            }),
        }
    }
}

/// Runs storage steps (beside the storage tasks) until no flush or compaction is due and the
/// counters stay unchanged for half a second (at most ten minutes), so a measurement window
/// starts without the load's compaction debt.
///
/// A storage task steps a long compaction while it holds the tree's compaction state, and
/// `maintain_storage` then finds nothing to do, so a compaction longer than the quiet window
/// was still running when the window closed (Phase 26 `lsm-reads`: an L1 → L2 push-down of
/// about 0.7 s, then abandoned at the engine's drop and redone by the reopened engines). After
/// each quiet window, every LSM table's due compactions run here to completion (a compaction a
/// task is stepping is finished first), and the window starts again if one installed.
pub fn settle_storage(engine: &Engine) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(600) {
        settle_quiet(engine, started);
        if !finish_compactions(engine) {
            return;
        }
    }
}

fn settle_quiet(engine: &Engine, started: Instant) {
    let mut quiet_since = Instant::now();
    let mut last = (u64::MAX, u64::MAX);
    while started.elapsed() < Duration::from_secs(600) {
        let busy = engine.maintain_storage();
        let s = engine.lsm_stats();
        if busy || (s.flushes, s.compactions) != last {
            last = (s.flushes, s.compactions);
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= Duration::from_millis(500) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Runs every LSM table's due compactions to completion (table ids are dense and tables are
/// never dropped). Returns whether one installed.
fn finish_compactions(engine: &Engine) -> bool {
    let mut any = false;
    for id in 0u32.. {
        let table = nexdb_core::TableId::new(id);
        if engine.begin_read_only().table_def(table).is_err() {
            break;
        }
        if engine.lsm_status(table).is_none() {
            continue;
        }
        while engine.lsm_compact(table).expect("settle compaction") {
            any = true;
        }
    }
    any
}

fn cache_counters(engine: &Engine) -> [u64; 5] {
    let c = engine.lsm_cache_stats();
    [
        c.hits,
        c.misses,
        c.filter_probes,
        c.filter_negatives,
        c.filter_false_positives,
    ]
}

/// One lock class of the latency run (Phase 8 exit criterion 5).
#[derive(Debug, Default)]
pub struct LockLine {
    /// The lock class.
    pub class: String,
    /// Holds during the run.
    pub holds: u64,
    /// Hold p50, p99 and p99.9 (upper bounds of the log2 histogram buckets) and the maximum.
    pub hold: [Duration; 4],
    /// Mean hold.
    pub hold_mean: Duration,
    /// Mean and maximum wait.
    pub wait: [Duration; 2],
    /// Maximum work (rows) per hold since the last `Engine::reset_maxima` (the latency run
    /// resets at its start).
    pub max_work: u64,
    /// The hold-time histogram during the run, as (bucket upper bound in µs, holds), non-empty
    /// buckets only.
    pub histogram: Vec<(u64, u64)>,
}

/// The lock statistics accumulated between `before` and `after` (maxima are since the last
/// `Engine::reset_maxima`, which the latency run calls at its start).
pub(crate) fn lock_lines(
    before: &[(nexdb_txn::LockClass, nexdb_txn::LockStatsSnapshot)],
    after: Vec<(nexdb_txn::LockClass, nexdb_txn::LockStatsSnapshot)>,
) -> Vec<LockLine> {
    after
        .into_iter()
        .zip(before)
        .filter(|((_, a), _)| a.count > 0)
        .map(|((class, a), (_, b))| {
            let mut d = a.clone();
            d.count -= b.count;
            d.hold_total -= b.hold_total;
            d.wait_total -= b.wait_total;
            for (h, o) in d.histogram.iter_mut().zip(&b.histogram) {
                *h -= o;
            }
            LockLine {
                class: format!("{class:?}"),
                holds: d.count,
                hold: [
                    d.hold_quantile(0.5),
                    d.hold_quantile(0.99),
                    d.hold_quantile(0.999),
                    d.hold_max,
                ],
                hold_mean: d.hold_mean(),
                wait: [
                    d.wait_total
                        .checked_div(u32::try_from(d.count.max(1)).unwrap_or(u32::MAX))
                        .unwrap_or_default(),
                    d.wait_max,
                ],
                max_work: d.max_work,
                histogram: d
                    .histogram
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| **n > 0)
                    .map(|(i, n)| (1u64 << i, *n))
                    .collect(),
            }
        })
        .collect()
}

fn logical_bytes(row: Option<&nexdb_core::Row>) -> usize {
    match row {
        None => 8,
        Some(row) => {
            let mut w = nexdb_log::codec::Writer::new();
            nexdb_log::codec::put_row(&mut w, row);
            w.into_bytes().len()
        }
    }
}

/// Nearest-rank p50 / p99 / max of `v` (sorted in place).
fn p50_p99_max<T: Copy + Ord + Default>(v: &mut [T]) -> [T; 3] {
    v.sort_unstable();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let at = |q: f64| {
        v.get(((v.len().max(1) - 1) as f64 * q) as usize)
            .copied()
            .unwrap_or_default()
    };
    [at(0.5), at(0.99), v.last().copied().unwrap_or_default()]
}

/// The latency run: paced writers, readers doing point reads, forced index facet counts and
/// forced column aggregates (no row-path full scans), GC, compaction and checkpoints in the
/// background; `mode` adds heavy maintenance or removes the representations (control run).
#[allow(clippy::too_many_lines)]
pub fn latency(
    rows: i64,
    window: Duration,
    commit_rate: f64,
    seed: u64,
    lock_stats: bool,
    mode: LatencyMode,
) -> Latencies {
    latency_with(
        rows,
        window,
        commit_rate,
        seed,
        lock_stats,
        mode,
        &LatencyOptions::default(),
    )
}

/// [`latency`] with the storage and WAL segment size of `opts`. Every second it takes the
/// commit-section anatomy window and the longest `SimVfs` mutex hold (Phase 13b item 2a).
#[allow(clippy::too_many_lines)]
pub fn latency_with(
    rows: i64,
    window: Duration,
    commit_rate: f64,
    seed: u64,
    lock_stats: bool,
    mode: LatencyMode,
    opts: &LatencyOptions,
) -> Latencies {
    let representations = mode != LatencyMode::Control;
    let heavy = mode == LatencyMode::Heavy;
    let reps = if representations {
        crate::workload::Representations::IndexOnly
    } else {
        crate::workload::Representations::None
    };
    let (engine, executor, vfs) = background_engine_reps(rows, seed, lock_stats, reps, opts);
    let mut first_new_id = rows;
    if opts.storage.is_lsm() {
        // The load's flush and compaction debt is not the workload's (Phase 13b item 8).
        settle_storage(&engine);
        // Another start point of the level-0 cycle (one flush per tree per round).
        let mut rng = ChaCha8Rng::seed_from_u64(seed * 13 + 5);
        let zipf = Zipf::default();
        for _ in 0..opts.l0_phase {
            let mut tx = engine.begin();
            for _ in 0..200 {
                tx.insert(ITEMS, gen_row(&mut rng, &zipf, first_new_id))
                    .expect("insert");
                first_new_id += 1;
            }
            for i in 0..800 {
                let key = rng.random_range(0..rows);
                if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
                    if i < 100 {
                        tx.delete(ITEMS, rid).expect("delete");
                    } else {
                        let mut values = old.values().to_vec();
                        values[2] = Value::Int64(rng.random_range(0..1_000_000));
                        tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                            .expect("update");
                    }
                }
            }
            tx.commit().expect("phase commit");
            engine.checkpoint_flushing().expect("flushing checkpoint");
            settle_storage(&engine);
        }
        if opts.l0_phase > 0 {
            let s = engine.lsm_status(ITEMS).expect("LSM table");
            println!(
                "l0 phase {}: level 0 at the window's start: rows {}, keys {}",
                opts.l0_phase, s.row_runs[0], s.key_runs[0]
            );
        }
    }
    if representations {
        // The harness measures attached representations only (Phase 11 spec).
        assert_eq!(
            engine.index_lifecycle(INDEX),
            Some(nexdb_txn::Lifecycle::Attached)
        );
    }
    // Heavy: the first rolling pin, with 12 000 rows updated under it (index dirty set).
    let mut rolling: VecDeque<(Instant, nexdb_txn::Txn<'_>)> = VecDeque::new();
    if heavy {
        rolling.push_back((Instant::now(), engine.begin_read_only()));
        let mut rng = ChaCha8Rng::seed_from_u64(seed * 7 + 3);
        let n = usize::try_from(rows.min(12_000)).expect("fits");
        update_distinct(&engine, rows, n, &mut rng);
        engine.gc();
    }
    // Maxima are windowed: the run reports its own (code review of item 8, finding 5).
    engine.reset_maxima();
    let lsm0 = (engine.lsm_stats(), cache_counters(&engine));
    vfs.measure_holds(lock_stats);
    engine.take_anatomy_window();
    vfs.take_holds();
    let anatomy_windows = Mutex::new(Vec::new());
    let locks0 = engine.lock_stats();
    let sync0 = SyncCounters::take(&engine);
    let rechecked0 = engine.index_stats().rechecked.load(Ordering::Relaxed);
    let zipf = Zipf::default();
    let wal0 = vfs.appended_bytes("wal-");
    let ckpt0 = vfs.appended_bytes("0"); // id-named component files (Phase 13a)
    let reps0 = engine.checkpoint_stats();
    let rep_bytes = |s: &nexdb_log::checkpoint::CheckpointStats| s.index_bytes - reps0.index_bytes;
    let manifest0 = vfs.appended_bytes("MANIFEST-");
    let sources0 = ByteSources::take(&engine, &vfs);
    let done = AtomicBool::new(false);
    let logical = AtomicUsize::new(0);
    let commits = AtomicUsize::new(0);
    // Phase 26 (`--commits N`): write transactions begun and not refunded; a writer begins one
    // only while fewer than `N` are, and refunds it if it commits nothing, so exactly `N`
    // commit.
    let issued = AtomicUsize::new(0);
    let harness = Mutex::new(([0u64; 2], Vec::<Level0Sample>::new()));
    let samples: Mutex<BTreeMap<&'static str, Vec<Duration>>> = Mutex::new(BTreeMap::new());
    let not_covered: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());
    let pins: Mutex<Vec<Duration>> = Mutex::new(Vec::new());
    let backlogs: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    // Index lag samples; dirty-set sizes.
    let lags: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let dirty: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let next_id = std::sync::atomic::AtomicI64::new(first_new_id);
    let started = Instant::now();
    let record = |name: &'static str, d: Duration| {
        samples
            .lock()
            .expect("samples")
            .entry(name)
            .or_default()
            .push(d);
    };
    let sync_stats = engine.sync_stats();
    std::thread::scope(|scope| {
        for w in 0..2u64 {
            let (record, done, logical, commits, zipf, next_id, issued) =
                (&record, &done, &logical, &commits, &zipf, &next_id, &issued);
            let engine = &engine;
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed * 10 + w);
                let interval = Duration::from_secs_f64(2.0 / commit_rate);
                let mut intended = Instant::now();
                while !done.load(Ordering::Acquire) {
                    if let Some(n) = opts.commits
                        && issued.fetch_add(1, Ordering::AcqRel) >= n
                    {
                        // The other writer holds the last ones (it refunds or commits them).
                        issued.fetch_sub(1, Ordering::AcqRel);
                        break;
                    }
                    intended += interval;
                    if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    let mut tx = engine.begin();
                    let mut bytes = 0;
                    let kind = rng.random_range(0..10);
                    let mut key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                    if heavy && kind >= 3 && rng.random_bool(0.1) {
                        key = rng.random_range(0..100); // hot rows
                    }
                    if kind < 2 {
                        let row = gen_row(&mut rng, zipf, next_id.fetch_add(1, Ordering::Relaxed));
                        bytes += logical_bytes(Some(&row));
                        tx.insert(ITEMS, row).expect("insert");
                    } else if let Some((rid, old)) =
                        tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read")
                    {
                        if kind < 3 {
                            bytes += logical_bytes(None);
                            tx.delete(ITEMS, rid).expect("delete");
                        } else {
                            let mut values = old.values().to_vec();
                            values[2] = Value::Int64(rng.random_range(0..1_000_000));
                            let row = nexdb_core::Row::new(values);
                            bytes += logical_bytes(Some(&row));
                            tx.update(ITEMS, rid, row).expect("update");
                        }
                    }
                    let single_row = bytes > 0; // exactly one mutation
                    let active = sync_stats.maintenance_active.load(Ordering::Relaxed);
                    let episodes = sync_stats.maintenance_episodes.load(Ordering::Relaxed);
                    let t = Instant::now();
                    let result = tx.commit();
                    let commit_call = t.elapsed();
                    let during = active > 0
                        || sync_stats.maintenance_episodes.load(Ordering::Relaxed) != episodes;
                    if let Ok(Some(_)) = result {
                        logical.fetch_add(bytes, Ordering::Relaxed);
                        let c = commits.fetch_add(1, Ordering::AcqRel) + 1;
                        if opts.commits.is_some_and(|n| c >= n) {
                            done.store(true, Ordering::Release);
                        }
                        record("write txn (from intended start)", intended.elapsed());
                        if single_row {
                            record("single-row commit() call", commit_call);
                            record(
                                if during {
                                    "single-row commit() call, maintenance episode"
                                } else {
                                    "single-row commit() call, no maintenance episode"
                                },
                                commit_call,
                            );
                        }
                    } else if opts.commits.is_some() {
                        issued.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            });
        }
        for r in 0..2u64 {
            let (record, done, zipf, pins, next_id) = (&record, &done, &zipf, &pins, &next_id);
            let not_covered = &not_covered;
            let timed =
                move |name: &'static str, t: Instant, result: nexdb_core::Result<_>| match result {
                    Ok(_) => record(name, t.elapsed()),
                    Err(nexdb_core::Error::NotCovered { .. }) => {
                        *not_covered
                            .lock()
                            .expect("not covered")
                            .entry(name)
                            .or_default() += 1;
                    }
                    Err(e) => panic!("{name}: {e:?}"),
                };
            let engine = &engine;
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed * 10 + 5 + r);
                while !done.load(Ordering::Acquire) {
                    let pinned = Instant::now();
                    let tx = engine.begin_read_only();
                    let t = Instant::now();
                    match rng.random_range(0..10) {
                        7..=8 if representations => {
                            let c = zipf.name(zipf.sample(&mut rng)).clone();
                            let q = Query::table("items")
                                .filter(col("category").eq(lit(Value::Text(c))))
                                .agg(count_star());
                            timed(
                                "index facet count (Zipf category)",
                                t,
                                execute(&tx, &q.force_access_path(AccessPath::Index)),
                            );
                        }
                        _ => {
                            let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                            tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read");
                            record("point read", t.elapsed());
                        }
                    }
                    drop(tx);
                    pins.lock().expect("pins").push(pinned.elapsed());
                }
            });
        }
        scope.spawn(|| {
            // Every committed record is checked against the row-level rules (Phase 10 spec).
            let mut validator = ShadowValidator::attach(&engine).expect("shadow validator");
            let now = Instant::now();
            let (mut last_sample, mut last_versions, mut last_ckpt) = (now, now, now);
            let mut last_pin = now;
            let mut last_window = now;
            let mut last_level0 = now;
            // Harness checkpoints and gc rounds so far (Phase 26, finding M1).
            let (mut checkpoints, mut gc_rounds) = (0u64, 0u64);
            let due = |every: Option<usize>, done: u64| {
                every.is_some_and(|k| {
                    commits.load(Ordering::Acquire) as u64 >= (done + 1) * k as u64
                })
            };
            let checkpoint = |checkpoints: &mut u64| {
                let t = Instant::now();
                engine.checkpoint().expect("checkpoint");
                record("checkpoint", t.elapsed());
                *checkpoints += 1;
            };
            let level0 = || {
                let s = engine.lsm_status(ITEMS).unwrap_or_default();
                Level0Sample {
                    second: started.elapsed().as_secs(),
                    commits: commits.load(Ordering::Acquire),
                    runs: [s.row_runs[0], s.key_runs[0]],
                    bytes: s.level0_bytes,
                }
            };
            let mut samples = Vec::new();
            while !done.load(Ordering::Acquire)
                && (opts.commits.is_some() || started.elapsed() < window)
            {
                std::thread::sleep(Duration::from_millis(10));
                if opts.storage.is_lsm() && last_level0.elapsed() >= Duration::from_secs(10) {
                    samples.push(level0());
                    last_level0 = Instant::now();
                }
                if last_window.elapsed() >= Duration::from_secs(1) {
                    anatomy_windows.lock().expect("anatomy").push((
                        started.elapsed().as_secs(),
                        engine.take_anatomy_window(),
                        vfs.take_holds(),
                    ));
                    last_window = Instant::now();
                }
                if representations {
                    let visible = engine.visible_ts().get();
                    let upper = engine.index_coverage(INDEX).map_or(0, |c| c.upper.get());
                    lags.lock()
                        .expect("lags")
                        .push(visible.saturating_sub(upper));
                    if let Some(d) = engine.index_dirty_len(INDEX) {
                        dirty.lock().expect("dirty").push(d);
                    }
                }
                if heavy && last_pin.elapsed() >= Duration::from_secs(1) {
                    rolling.push_back((Instant::now(), engine.begin_read_only()));
                    while rolling
                        .front()
                        .is_some_and(|(t, _)| t.elapsed() > Duration::from_secs(20))
                    {
                        rolling.pop_front();
                    }
                    last_pin = Instant::now();
                }
                if last_sample.elapsed() >= Duration::from_millis(100) {
                    validator.drain();
                    if opts.gc_commits.is_none() {
                        engine.gc();
                        gc_rounds += 1;
                    }
                    last_sample = Instant::now();
                }
                if due(opts.gc_commits, gc_rounds) {
                    engine.gc();
                    gc_rounds += 1;
                }
                // Counting versions walks the row store under its read lock, which delays
                // commits; sample it once a second and report how long it holds the lock.
                if last_versions.elapsed() >= Duration::from_secs(1) {
                    let t = Instant::now();
                    let versions = engine.version_count(ITEMS);
                    record("version count sample (store read lock)", t.elapsed());
                    backlogs.lock().expect("backlogs").push(versions);
                    last_versions = Instant::now();
                }
                if opts.checkpoint_commits.is_some() {
                    if due(opts.checkpoint_commits, checkpoints) {
                        checkpoint(&mut checkpoints);
                    }
                } else if !opts.checkpoint_every.is_zero()
                    && last_ckpt.elapsed() >= opts.checkpoint_every
                {
                    checkpoint(&mut checkpoints);
                    last_ckpt = Instant::now();
                }
            }
            done.store(true, Ordering::Release);
            // The window's due commit-driven rounds, so their counts are `commits / N`.
            while due(opts.gc_commits, gc_rounds) {
                engine.gc();
                gc_rounds += 1;
            }
            while due(opts.checkpoint_commits, checkpoints) {
                checkpoint(&mut checkpoints);
            }
            if opts.storage.is_lsm() {
                samples.push(level0());
            }
            validator.drain();
            *harness.lock().expect("harness") = ([checkpoints, gc_rounds], samples);
        });
    });
    drop(rolling);
    let elapsed = started.elapsed().as_secs_f64();
    let lag_line = |mut v: Vec<u64>| {
        let n = v.len();
        (p50_p99_max(&mut v), n)
    };
    let index_lag = lag_line(lags.into_inner().expect("lags"));
    let mut windows = anatomy_windows.into_inner().expect("anatomy");
    windows.push((
        started.elapsed().as_secs(),
        engine.take_anatomy_window(),
        vfs.take_holds(),
    ));
    vfs.measure_holds(false);
    let mut out = Latencies {
        storage: format!("{:?}", opts.storage),
        segment_size: engine.wal_segment_size(),
        anatomy: AnatomyReport::from_windows(windows),
        not_covered: not_covered.into_inner().expect("not covered"),
        index_lag,
        dirty_rows: p50_p99_max(&mut dirty.into_inner().expect("dirty")),
        ..Latencies::default()
    };
    let p3 = |v: &[Duration]| {
        [
            percentile(v, 50.0),
            percentile(v, 99.0),
            percentile(v, 99.9),
        ]
    };
    for (name, v) in samples.into_inner().expect("samples") {
        match name {
            "single-row commit() call" => out.single_row_commit = (p3(&v), v.len()),
            "single-row commit() call, maintenance episode" => {
                out.single_row_commit_windows[0] = (p3(&v), v.len());
            }
            "single-row commit() call, no maintenance episode" => {
                out.single_row_commit_windows[1] = (p3(&v), v.len());
                continue;
            }
            _ => {}
        }
        if name.starts_with("single-row commit() call,") {
            continue;
        }
        out.ops.insert(
            name,
            (
                [
                    percentile(&v, 50.0),
                    percentile(&v, 95.0),
                    percentile(&v, 99.0),
                ],
                v.len(),
            ),
        );
    }
    let pins = pins.into_inner().expect("pins");
    out.pins = [percentile(&pins, 50.0), percentile(&pins, 99.0)];
    let mut versions = backlogs.into_inner().expect("backlogs");
    let [_, p99, max] = p50_p99_max(&mut versions);
    out.version_backlog = [max, p99];
    #[allow(clippy::cast_precision_loss)]
    {
        let logical = logical.load(Ordering::Relaxed).max(1) as f64;
        let wal = (vfs.appended_bytes("wal-") - wal0) as f64;
        let ckpt = (vfs.appended_bytes("0") - ckpt0) as f64;
        let manifest = (vfs.appended_bytes("MANIFEST-") - manifest0) as f64;
        out.write_amplification = [wal / logical, (wal + ckpt + manifest) / logical];
        let window = rep_bytes(&engine.checkpoint_stats());
        out.representation_file_bytes = [window, window];
        out.commits_per_s = commits.load(Ordering::Relaxed) as f64 / elapsed;
        let answered = out
            .ops
            .get("index facet count (Zipf category)")
            .map_or(0, |(_, n)| *n);
        let rechecked = engine.index_stats().rechecked.load(Ordering::Relaxed) - rechecked0;
        out.rechecks_per_index_query = rechecked as f64 / answered.max(1) as f64;
    }
    out.commits = commits.load(Ordering::Acquire);
    let (counts, level0) = harness.into_inner().expect("harness");
    out.harness_checkpoints_gc = counts;
    out.level0_max = level0.iter().fold((0, 0), |(r, b), s| {
        (
            r.max(s.runs[0]).max(s.runs[1]),
            b.max(s.bytes[0]).max(s.bytes[1]),
        )
    });
    out.level0 = level0;
    out.window_bytes = ByteSources::take(&engine, &vfs).since(&sources0);
    {
        let roots = engine.lsm_status(ITEMS).map_or(0, |s| {
            s.row_runs.iter().chain(&s.key_runs).sum::<usize>() + s.index_runs
        });
        let handles = vfs.open_handles_ending(".run");
        #[allow(clippy::cast_precision_loss)]
        let per_million = handles as f64 * 1e6 / rows.max(1) as f64;
        out.open_run_handles = (handles, roots, per_million);
    }
    if opts.storage.is_lsm() {
        out.lsm = Some(LsmLine::since(
            &lsm0.0,
            lsm0.1,
            &engine,
            vfs.appended_bytes("wal-") - wal0,
        ));
        let debt0 = ByteSources::take(&engine, &vfs);
        // The window's owed work (exit criterion 11): flush the memtables, drain level 0,
        // settle; the files and manifests written meanwhile count against the window.
        let files0 = vfs.appended_bytes("0") + vfs.appended_bytes("MANIFEST-");
        let runs0 = engine.lsm_stats();
        engine.checkpoint_flushing().expect("flushing checkpoint");
        engine.lsm_drain_level0(ITEMS).expect("level-0 drain");
        let drained = engine.lsm_status(ITEMS).expect("LSM table");
        assert_eq!(
            (drained.row_runs[0], drained.key_runs[0]),
            (0, 0),
            "level 0 of both trees drained"
        );
        settle_storage(&engine);
        engine.checkpoint().expect("checkpoint");
        let debt = vfs.appended_bytes("0") + vfs.appended_bytes("MANIFEST-") - files0;
        out.debt_bytes = Some(ByteSources::take(&engine, &vfs).since(&debt0));
        let runs1 = engine.lsm_stats();
        out.debt_run_bytes = Some([
            runs1.row_tree_bytes - runs0.row_tree_bytes,
            runs1.flush_bytes + runs1.compaction_bytes - runs0.flush_bytes - runs0.compaction_bytes,
        ]);
        out.representation_file_bytes[1] = rep_bytes(&engine.checkpoint_stats());
        #[allow(clippy::cast_precision_loss)]
        {
            let logical = logical.load(Ordering::Relaxed).max(1) as f64;
            out.write_amplification_with_debt =
                Some(out.write_amplification[1] + debt as f64 / logical);
            out.with_debt_over_wal = out
                .write_amplification_with_debt
                .map(|d| d / out.write_amplification[0].max(f64::MIN_POSITIVE));
        }
    }
    out.locks = lock_lines(&locks0, engine.lock_stats());
    out.sync = SyncCounters::take(&engine).line_since(&sync0, &engine);
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    println!("latency run ({mode:?}): {out:#?}");
    out
}

/// Commit holds while every commit interns a new value in an index (code review of Phase 11
/// items 6 and 7, finding 3): `n` single-row inserts, each with a distinct indexed value, on a
/// table with one index (no executor; the index attaches before the inserts). Returns the
/// `Commit` hold p99 / p99.9 / max and the `commit()` call p99.9 / max.
pub fn new_values(n: i64) -> ([Duration; 3], [Duration; 2]) {
    use nexdb_core::{ColumnDef, ColumnId, TableDefInput};
    let config = nexdb_txn::EngineConfig {
        lock_stats: true,
        ..engine_config(None)
    };
    let engine = Engine::create(Arc::new(SimVfs::new(1)), config).expect("create");
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    engine
        .create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("k"), col("v")],
            primary_key: vec![ColumnId::ZERO],
        })
        .expect("table");
    let (index, _) = engine
        .create_index("t_v", nexdb_core::TableId::ZERO, ColumnId::new(1))
        .expect("index");
    assert!(engine.wait_for_index(index, engine.visible_ts(), Duration::from_secs(10)));
    let locks0 = engine.lock_stats();
    let mut calls = Vec::with_capacity(usize::try_from(n).unwrap_or(0));
    for k in 0..n {
        let mut tx = engine.begin();
        tx.insert(
            nexdb_core::TableId::ZERO,
            nexdb_core::Row::new(vec![Value::Int64(k), Value::Int64(k)]),
        )
        .expect("insert");
        let t = Instant::now();
        tx.commit().expect("commit");
        calls.push(t.elapsed());
    }
    let commit = lock_lines(&locks0, engine.lock_stats())
        .into_iter()
        .find(|l| l.class == "Commit")
        .expect("commit holds");
    let holds = [commit.hold[1], commit.hold[2], commit.hold[3]];
    let call = [
        percentile(&calls, 99.9),
        calls.iter().max().copied().unwrap_or_default(),
    ];
    println!(
        "new values: {n} commits, Commit hold p99 / p99.9 / max {holds:?}, commit() p99.9 / max {call:?}"
    );
    (holds, call)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// Code review of items 2a, 2b and 8 (H1): a commit that only waited for the `SimVfs`
    /// mutex counts as waiting, not as overlapping a long `SimVfs` hold; a hold by another
    /// file's operation counts as both.
    #[test]
    fn simvfs_overlap_counts_holds_without_the_wait() {
        use nexdb_txn::anatomy::{AnatomyWindow, CommitPhase, SectionAnatomy, SectionKind};
        let commit = |total| {
            let mut phases = [Duration::ZERO; nexdb_txn::anatomy::PHASES];
            phases[CommitPhase::WalAppend as usize] = total;
            AnatomyWindow {
                longest: Some(SectionAnatomy {
                    kind: SectionKind::Commit,
                    total,
                    phases,
                    rollover: false,
                }),
                ..AnatomyWindow::default()
            }
        };
        let sim = |op, file: &str, d| nexdb_log::SimHold {
            duration: d,
            op,
            file: file.to_owned(),
            len: 0,
        };
        let windows = vec![
            // The commit's append waited 9 ms and held 1 ms.
            (
                1,
                commit(ms(10)),
                nexdb_log::SimHolds {
                    hold: sim("append", "wal-1.log", ms(1)),
                    wait: sim("append", "wal-1.log", ms(9)),
                },
            ),
            // A checkpoint file's sync held 8 ms; the append waited 7 ms.
            (
                2,
                commit(ms(10)),
                nexdb_log::SimHolds {
                    hold: sim("sync", "1.tbl", ms(8)),
                    wait: sim("append", "wal-1.log", ms(7)),
                },
            ),
            // Below 1 ms: not counted.
            (
                3,
                commit(Duration::from_micros(500)),
                nexdb_log::SimHolds::default(),
            ),
        ];
        let r = AnatomyReport::from_windows(windows);
        assert_eq!(r.simvfs_overlap, [1, 1, 2, 2]);
        assert_eq!(r.top[0].simvfs_wait.0, 9_000);
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let v: Vec<Duration> = (1..=9).rev().map(ms).collect();
        assert_eq!(percentile(&v, 50.0), ms(5));
        assert_eq!(percentile(&v, 0.0), ms(1));
        assert_eq!(percentile(&v, 100.0), ms(9));
        assert_eq!(percentile(&[], 99.0), Duration::ZERO);
    }

    #[test]
    fn growth_fits_a_slope_and_sustained_uses_it() {
        let at: Vec<Duration> = (0..100).map(|i| ms(i * 100)).collect();
        let flat: Vec<Duration> = (0..100)
            .map(|i| ms(if i % 10 == 0 { 50 } else { 0 }))
            .collect();
        let rising: Vec<Duration> = (0..100).map(|i| ms(50 + i * 40 / 100)).collect();
        let window = Duration::from_secs(10);
        assert!(growth(&at, &flat, window).abs() < 0.005);
        let g = growth(&at, &rising, window);
        assert!((g - 0.040).abs() < 0.002, "{g}");
        let mut r = V2Result {
            target_rows_per_s: 10_000.0,
            achieved_rows_per_s: 9_600.0,
            index_lag: [Duration::ZERO; 3],
            thirds: [Duration::ZERO; 2],
            growth: 0.0,
            disconnects: 0,
        };
        assert!(r.sustained());
        r.growth = g;
        assert!(!r.sustained(), "a backlog rising 40 ms is not sustained");
        r.growth = 0.0;
        r.achieved_rows_per_s = 9_000.0;
        assert!(!r.sustained());
    }
}

/// One read kind of [`lsm_reads`]: latency p50 / p99, operations, and per operation the
/// blocks touched through the cache, the blocks read from the `Vfs` (cache misses) and rows
/// returned.
#[derive(Debug, Default)]
pub struct ReadLine {
    /// p50 / p99 per operation.
    pub latency: [Duration; 2],
    /// Operations measured.
    pub ops: usize,
    /// Blocks touched per operation (cache hits + misses; 0 for the reference authority).
    pub blocks_per_op: f64,
    /// Blocks read from the `Vfs` per operation (cache misses).
    pub reads_per_op: f64,
    /// Rows returned per operation.
    pub rows_per_op: f64,
    /// Bloom filter probes, negatives and false positives (counted from above) per
    /// operation.
    pub bloom_per_op: [f64; 3],
    /// Blocks the cache held after the pass (reported: how many blocks the capacity holds).
    pub cache_blocks: u64,
    /// Phase 21 (exit 5): entries-block values decoded per operation (`entry_values_decoded`,
    /// whole and projected; 0 for the reference authority).
    pub values_decoded_per_op: f64,
}

/// [`lsm_reads`] results for one storage and cache state.
#[derive(Debug, Default)]
pub struct ReadsReport {
    /// `Lsm` or `Reference`, and `cold` (the first pass of a kind on an engine just reopened:
    /// empty block cache) or `warm` (the same operations again right after).
    pub run: String,
    /// Per read kind.
    pub reads: BTreeMap<&'static str, ReadLine>,
    /// Bloom filter probes, negatives, false positives over the run's point reads by key
    /// (present and absent keys), and the false-positive rate `fp / (negatives + fp)`.
    pub bloom: ([u64; 3], f64),
    /// Cache hit rate over this run.
    pub cache_hit_rate: f64,
    /// The row tree's and the key tree's runs per level (LSM).
    pub shape: ([usize; 7], [usize; 7]),
    /// Phase 23 (exit 11): the backfill of the ordered index `(category, id)` the index read
    /// kinds use, from create to `IndexReady` (reported, not gated).
    pub index_build: Duration,
}

/// Point reads by key (present and absent) and by `RowId`, `RowId` ranges of 100 and 10 000
/// and key ranges of 100 (Phase 13b exit criterion 9, test plan "LSM vs reference reads"):
/// `rows` rows of the experiment table loaded, every tenth deleted (absent keys inside the
/// runs' key ranges, for the Bloom filter), checkpointed and settled. For each read kind the
/// engine is reopened (empty block cache), the kind's `ops` operations run once (cold) and
/// again (warm), single-threaded (a tenth as many ranges of 10 000). Returns the cold and the
/// warm report.
///
/// # Panics
///
/// On engine errors.
pub fn lsm_reads(
    rows: i64,
    ops: usize,
    seed: u64,
    storage: nexdb_txn::RowStorage,
) -> Vec<ReadsReport> {
    lsm_reads_with(rows, ops, seed, storage, Unsettled::Settled)
}

/// The state `lsm-reads` reads after its settled load (Phase 26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsettled {
    /// The settled load itself.
    Settled,
    /// Item 26a/0 (`--unsettled`, finding M4): `rows / 10` updates, no settle and no flushing
    /// checkpoint after them (run names end in ` unsettled`).
    Updates,
    /// Spec note 71 (`--unsettled-updates N`, reported, not gated): `N` rounds of `rows / 10`
    /// updates, each round's memtable frozen and flushed (one level-0 run per round unless the
    /// storage task merges them), then read with no settle: several flushes' worth of updates
    /// in level 0, so the tiered level 0's read cost shows (run names end in
    /// ` unsettled-updates N`).
    FlushedUpdates(usize),
}

/// [`lsm_reads`] reading the state `unsettled` names: with [`Unsettled::Updates`] (Phase 26
/// item 26a/0, finding M4) `rows / 10` updates of random present keys follow the settled load
/// (1 000 per commit), and the kinds read that state with no settle and no flushing
/// checkpoint after the updates: level 0 as the storage policy left it; with
/// [`Unsettled::FlushedUpdates`] several such rounds, each flushed.
///
/// # Panics
///
/// On engine errors.
#[allow(clippy::too_many_lines)]
pub fn lsm_reads_with(
    rows: i64,
    ops: usize,
    seed: u64,
    storage: nexdb_txn::RowStorage,
    unsettled: Unsettled,
) -> Vec<ReadsReport> {
    let vfs = Arc::new(SimVfs::new(seed));
    let config = || {
        let executor = ThreadExecutor::new();
        (
            nexdb_txn::EngineConfig {
                row_storage: storage,
                ..engine_config(Some(executor.clone()))
            },
            executor,
        )
    };
    let (cfg, executor) = config();
    let engine = Engine::create(vfs.clone(), cfg).expect("create");
    engine
        .create_table(crate::data::items_table())
        .expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    drop(crate::data::load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    for start in (0..rows).step_by(10_000) {
        let mut tx = engine.begin();
        for k in (start..(start + 10_000).min(rows)).step_by(10) {
            let (rid, _) = tx
                .get_by_pk(ITEMS, &[Value::Int64(k)])
                .expect("read")
                .expect("loaded");
            tx.delete(ITEMS, rid).expect("delete");
        }
        tx.commit().expect("delete commit");
    }
    // Flushing checkpoints (work item 9: a plain one keeps small memtables in the WAL), so
    // the reads below read runs.
    engine.checkpoint_flushing().expect("checkpoint");
    engine.gc();
    if storage.is_lsm() {
        settle_storage(&engine);
        engine.checkpoint_flushing().expect("checkpoint");
    }
    let (rounds, flushed) = match unsettled {
        Unsettled::Settled => (0, false),
        Unsettled::Updates => (1, false),
        Unsettled::FlushedUpdates(n) => (n, true),
    };
    let mut rng = ChaCha8Rng::seed_from_u64(seed * 17 + 3);
    for _ in 0..rounds {
        let n = usize::try_from(rows / 10).expect("fits");
        let mut done = 0;
        while done < n {
            let mut tx = engine.begin();
            for _ in 0..1_000.min(n - done) {
                // A present key (every tenth was deleted above).
                let key = loop {
                    let k = rng.random_range(0..rows);
                    if k % 10 != 0 {
                        break k;
                    }
                };
                if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
                    let mut values = old.values().to_vec();
                    values[2] = Value::Int64(rng.random_range(0..1_000_000));
                    tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                        .expect("update");
                }
                done += 1;
            }
            tx.commit().expect("update commit");
        }
        if flushed {
            // The round's memtable as one level-0 run (the storage task may flush it first).
            engine.lsm_freeze(ITEMS).expect("freeze");
            while engine.lsm_flush(ITEMS).expect("flush") {}
        }
    }
    drop(engine);
    assert!(executor.panics().is_empty());
    let suffix = match unsettled {
        Unsettled::Settled => String::new(),
        Unsettled::Updates => " unsettled".to_owned(),
        Unsettled::FlushedUpdates(n) => format!(" unsettled-updates {n}"),
    };
    let mut reports = [
        ReadsReport {
            run: format!("{storage:?} cold{suffix}"),
            ..ReadsReport::default()
        },
        ReadsReport {
            run: format!("{storage:?} warm{suffix}"),
            ..ReadsReport::default()
        },
    ];
    let mut cache_totals = [[0u64; 2]; 2];
    let mut key_rng = ChaCha8Rng::seed_from_u64(seed * 13 + 1);
    let present: Vec<i64> = (0..ops)
        .map(|_| {
            loop {
                let k = key_rng.random_range(0..rows);
                if k % 10 != 0 {
                    break k;
                }
            }
        })
        .collect();
    let absent: Vec<i64> = (0..ops)
        .map(|_| key_rng.random_range(0..rows / 10) * 10)
        .collect();
    // Phase 21 (exit 5, "Measurement"): groups of 100 random present RowIds, sorted, as
    // indexes into `rids` (the same ids for one `get` each and for one `get_many`).
    let groups: Vec<Vec<usize>> = (0..(ops / 10).max(1))
        .map(|_| {
            let mut g: Vec<usize> = (0..100).map(|_| key_rng.random_range(0..ops)).collect();
            g.sort_unstable_by_key(|i| present[*i]);
            g.dedup_by_key(|i| present[*i]);
            g
        })
        .collect();
    // Reported, not gated (review of item 9): 100 sorted RowIds drawn within a window of
    // 1 000 sequences (deleted rows' ids included: they read as absent).
    let clustered: Vec<Vec<nexdb_core::RowId>> = (0..(ops / 10).max(1))
        .map(|_| {
            let from = key_rng.random_range(0..(rows - 1_000).max(1));
            let mut ids: Vec<nexdb_core::RowId> = (0..100)
                .map(|_| {
                    let seq = u64::try_from(from + key_rng.random_range(0..1_000)).expect("seq");
                    nexdb_core::RowId::new(seq)
                })
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        })
        .collect();
    let group_ids = |rids: &[nexdb_core::RowId], g: &[usize]| -> Vec<nexdb_core::RowId> {
        let mut ids: Vec<_> = g.iter().map(|i| rids[*i]).collect();
        ids.sort_unstable();
        ids
    };
    type Op<'a> = Box<dyn Fn(&nexdb_txn::Txn<'_>, usize, &[nexdb_core::RowId]) -> usize + 'a>;
    let mut kinds: Vec<(&'static str, usize, Op<'_>)> = vec![
        (
            "point by key",
            ops,
            Box::new(|tx, i, _| {
                usize::from(
                    tx.get_by_pk(ITEMS, &[Value::Int64(present[i])])
                        .expect("read")
                        .is_some(),
                )
            }),
        ),
        (
            "point by absent key",
            ops,
            Box::new(|tx, i, _| {
                usize::from(
                    tx.get_by_pk(ITEMS, &[Value::Int64(absent[i])])
                        .expect("read")
                        .is_some(),
                )
            }),
        ),
        (
            "point by RowId",
            ops,
            Box::new(|tx, i, rids| usize::from(tx.get(ITEMS, rids[i]).expect("read").is_some())),
        ),
        (
            "RowId range of 100",
            ops,
            Box::new(|tx, i, rids| {
                tx.scan_chunk(ITEMS, Some(rids[i]), 100)
                    .expect("chunk")
                    .rows
                    .len()
            }),
        ),
        (
            "RowId range of 10 000",
            (ops / 10).max(1),
            Box::new(|tx, i, rids| {
                // `Txn::scan_chunk` walks at most `work_batch` (the default `WORK_BOUND`)
                // chains per call (code review of item 8, M1): 10 000 chains in ten chunks.
                let (mut rows, mut left, mut after) = (0, 10_000, Some(rids[i]));
                while let Some(from) = after {
                    let chunk = tx.scan_chunk(ITEMS, Some(from), left).expect("chunk");
                    rows += chunk.rows.len();
                    left = left.saturating_sub(nexdb_txn::locks::WORK_BOUND);
                    after = chunk.resume_after.filter(|_| left > 0);
                }
                rows
            }),
        ),
        (
            "key range of 100",
            ops,
            Box::new(|tx, i, _| {
                let range = nexdb_model::history::value_range(
                    &tx.table_def(ITEMS).expect("def"),
                    std::ops::Bound::Included(Value::Int64(present[i])),
                    std::ops::Bound::Excluded(Value::Int64(present[i] + 100)),
                );
                tx.scan_range(ITEMS, &range).expect("range").len()
            }),
        ),
    ];
    kinds.push((
        "100 gets by RowId",
        groups.len(),
        Box::new(|tx, i, rids| {
            group_ids(rids, &groups[i])
                .iter()
                .filter(|id| tx.get(ITEMS, **id).expect("read").is_some())
                .count()
        }),
    ));
    kinds.push((
        "multi_get of 100 RowIds",
        groups.len(),
        Box::new(|tx, i, rids| {
            tx.get_many(ITEMS, &group_ids(rids, &groups[i]))
                .expect("read")
                .len()
        }),
    ));
    kinds.push((
        "100 clustered gets by RowId",
        clustered.len(),
        Box::new(|tx, i, _| {
            clustered[i]
                .iter()
                .filter(|id| tx.get(ITEMS, **id).expect("read").is_some())
                .count()
        }),
    ));
    kinds.push((
        "multi_get of 100 clustered RowIds",
        clustered.len(),
        Box::new(|tx, i, _| tx.get_many(ITEMS, &clustered[i]).expect("read").len()),
    ));
    // Phase 25 (item A0, exit 6; decision 6): the key range of 100 projected to the key
    // column, beside the whole-row kind, so the share of the row-image decode is measured.
    kinds.push((
        "key range of 100, ids only",
        ops,
        Box::new(|tx, i, _| {
            let range = nexdb_model::history::value_range(
                &tx.table_def(ITEMS).expect("def"),
                std::ops::Bound::Included(Value::Int64(present[i])),
                std::ops::Bound::Excluded(Value::Int64(present[i] + 100)),
            );
            tx.scan_range_columns(ITEMS, &range, &[nexdb_core::ColumnId::ZERO])
                .expect("range")
                .row_ids
                .len()
        }),
    ));
    // Phase 25 (item A0, exit 8): a column-primary table runs only its kinds (point by key,
    // reported cold and gated warm; the `RowId` range of 10 000; the ids-only key range).
    let column = storage == nexdb_txn::RowStorage::Column;
    if column {
        kinds.retain(|(name, ..)| {
            matches!(
                *name,
                "point by key" | "RowId range of 10 000" | "key range of 100, ids only"
            )
        });
    }
    // RowIds and categories of the present keys, read before any timed pass.
    let (rids, categories): (Vec<nexdb_core::RowId>, Vec<Value>) = {
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        let tx = engine.begin_read_only();
        let rids = present
            .iter()
            .map(|k| {
                let (rid, row) = tx
                    .get_by_pk(ITEMS, &[Value::Int64(*k)])
                    .expect("read")
                    .expect("present");
                (rid, row.values()[1].clone())
            })
            .unzip();
        drop(tx);
        drop(engine);
        assert!(executor.panics().is_empty());
        rids
    };
    let mut bloom_totals = [[0u64; 3]; 2];
    for (name, n, op) in &kinds {
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        measure_kind(
            &engine,
            name,
            *n,
            op,
            &rids,
            &mut reports,
            &mut cache_totals,
            &mut bloom_totals,
        );
        if storage.is_lsm() {
            let status = engine.lsm_status(ITEMS).unwrap_or_default();
            for r in &mut reports {
                r.shape = (status.row_runs, status.key_runs);
            }
        }
        drop(engine);
        assert!(executor.panics().is_empty());
    }
    if column {
        #[allow(clippy::cast_precision_loss)]
        for (pass, r) in reports.iter_mut().enumerate() {
            let [hits, misses] = cache_totals[pass];
            r.cache_hit_rate = hits as f64 / (hits + misses).max(1) as f64;
            let b = bloom_totals[pass];
            r.bloom = (b, b[2] as f64 / (b[1] + b[2]).max(1) as f64);
            println!("{r:#?}");
        }
        return reports.into_iter().collect();
    }
    // Phase 23 (exit 11, "Measurement"): after the existing kinds, so they ran without it,
    // the ordered index `(category, id)` is built by backfill and the index read kinds run on
    // engines reopened like the others. The spec's "unique (category, id)" is refused (a
    // unique list with every primary-key column is unique by construction, ADR 0029), so the
    // index is non-unique and the "unique point" kind reads the full tuple: one entry.
    let index = {
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        let started = Instant::now();
        let (i, _) = engine
            .create_ordered_index(
                "items_category_id",
                ITEMS,
                vec![nexdb_core::ColumnId::new(1), nexdb_core::ColumnId::ZERO],
                false,
            )
            .expect("ordered index");
        engine
            .wait_index_ready(i, Duration::from_secs(1_800))
            .expect("ordered index built");
        let built = started.elapsed();
        for r in &mut reports {
            r.index_build = built;
        }
        engine.checkpoint_flushing().expect("checkpoint");
        if storage.is_lsm() {
            settle_storage(&engine);
            engine.checkpoint_flushing().expect("checkpoint");
        }
        drop(engine);
        assert!(executor.panics().is_empty());
        i
    };
    let index_range = |tx: &nexdb_txn::Txn<'_>, eq: &[Value]| {
        let def = tx.table_def(ITEMS).expect("def");
        let cols = [
            nexdb_core::IndexColumn::of(&def, nexdb_core::ColumnId::new(1)),
            nexdb_core::IndexColumn::of(&def, nexdb_core::ColumnId::ZERO),
        ];
        nexdb_core::KeyRange::index(
            &cols,
            eq,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )
        .expect("index range")
    };
    let index_kinds: Vec<(&'static str, usize, Op<'_>)> = vec![
        (
            "index point (category, id)",
            ops,
            Box::new(|tx, i, _| {
                let range = index_range(tx, &[categories[i].clone(), Value::Int64(present[i])]);
                tx.index_range(index, &range, None)
                    .expect("index read")
                    .len()
            }),
        ),
        (
            "index 100 rows of a category",
            groups.len(),
            Box::new(|tx, i, _| {
                let range = index_range(tx, std::slice::from_ref(&categories[i]));
                tx.index_range(index, &range, Some(100))
                    .expect("index read")
                    .len()
            }),
        ),
        (
            "index 100 entries of a category",
            groups.len(),
            Box::new(|tx, i, _| {
                let range = index_range(tx, std::slice::from_ref(&categories[i]));
                tx.index_entries(index, &range, Some(100))
                    .expect("index read")
                    .len()
            }),
        ),
    ];
    // Their cache and Bloom counts stay out of the run's totals (exit 10 compares those with
    // pre runs, which had no index kinds).
    let (mut index_cache, mut index_bloom) = ([[0u64; 2]; 2], [[0u64; 3]; 2]);
    for (name, n, op) in &index_kinds {
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        measure_kind(
            &engine,
            name,
            *n,
            op,
            &rids,
            &mut reports,
            &mut index_cache,
            &mut index_bloom,
        );
        drop(engine);
        assert!(executor.panics().is_empty());
    }
    fixed_cost_kinds(
        &config,
        &vfs,
        index,
        rows,
        seed,
        storage,
        &present,
        &categories,
        &rids,
        &mut reports,
    );
    #[allow(clippy::cast_precision_loss)]
    for (pass, r) in reports.iter_mut().enumerate() {
        let [hits, misses] = cache_totals[pass];
        r.cache_hit_rate = hits as f64 / (hits + misses).max(1) as f64;
        let b = bloom_totals[pass];
        r.bloom = (b, b[2] as f64 / (b[1] + b[2]).max(1) as f64);
        println!("{r:#?}");
    }
    reports.into_iter().collect()
}

/// Phase 24 item 0a (exit 5, "the fixed per-query cost, measured"): after the Phase 23 index
/// kinds, the query kinds run on engines reopened like the others; a copy of `items` with a
/// bitmap index on `category` (the same rows) is loaded only before the last kind, its own,
/// so every other kind ran without it. The kinds, each beside the direct call it is compared
/// with: `query point by key` (through `nexdb_query::execute`) against `point by key`, `query first entry of a category`
/// (`category = c ORDER BY id LIMIT 1` through `items_category_id`) against `index first
/// entry of a category` (`Txn::index_range_keep` with `First { n: 1 }`), `plan only` (the
/// point query's `nexdb_query::plan`), the point query planned and run as two timed steps
/// (`query point by key: plan`, `query point by key: run`), and `query point by key, bitmap
/// copy` on the copy. Their cache and Bloom counts stay out of the run's totals, like the
/// index kinds'.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn fixed_cost_kinds(
    config: &dyn Fn() -> (nexdb_txn::EngineConfig, Arc<ThreadExecutor>),
    vfs: &Arc<SimVfs>,
    index: nexdb_core::IndexId,
    rows: i64,
    seed: u64,
    storage: nexdb_txn::RowStorage,
    present: &[i64],
    categories: &[Value],
    rids: &[nexdb_core::RowId],
    reports: &mut [ReadsReport; 2],
) {
    use nexdb_core::query::Order;
    const COPY: &str = "items_bitmap";
    const COPY_KIND: &str = "query point by key, bitmap copy";
    // The copy: the generator's rows again (the same seed), every tenth key left out as in
    // `items`; then its bitmap index, attached before the storage settles. Review of items
    // 0a–0b: built only before the last kind, its own, so no other kind's reopen rebuilds
    // its bitmap index (which would share their cold passes).
    let build_copy = || {
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        let mut def = crate::data::items_table();
        def.name = COPY.to_owned();
        let (copy, _) = engine.create_table(def).expect("copy table");
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let zipf = Zipf::default();
        for start in (0..rows).step_by(1_000) {
            let mut tx = engine.begin();
            for k in start..(start + 1_000).min(rows) {
                let row = gen_row(&mut rng, &zipf, k);
                if k % 10 != 0 {
                    tx.insert(copy, row).expect("copy insert");
                }
            }
            tx.commit().expect("copy commit");
        }
        let (i, _) = engine
            .create_index("items_bitmap_category", copy, nexdb_core::ColumnId::new(1))
            .expect("bitmap index");
        assert!(
            engine.wait_for_index(i, engine.visible_ts(), Duration::from_secs(1_800)),
            "copy index attached"
        );
        engine.checkpoint_flushing().expect("checkpoint");
        if storage.is_lsm() {
            settle_storage(&engine);
            engine.checkpoint_flushing().expect("checkpoint");
        }
        drop(engine);
        assert!(executor.panics().is_empty());
        i
    };
    let point = |table: &str, k: i64| Query::table(table).filter(col("id").eq(lit(k)));
    let first_of = |c: &Value| {
        Query::table("items")
            .filter(col("category").eq(lit(c.clone())))
            .order_by("id", Order::Asc)
            .limit(1)
    };
    // Plan and run of the point query, as timed by its split kind: cold then warm.
    let split: std::cell::RefCell<Vec<(Duration, Duration)>> = std::cell::RefCell::default();
    type Op<'a> = Box<dyn Fn(&nexdb_txn::Txn<'_>, usize, &[nexdb_core::RowId]) -> usize + 'a>;
    let kinds: Vec<(&'static str, usize, Op<'_>)> = vec![
        (
            "query point by key",
            present.len(),
            Box::new(|tx, i, _| {
                execute(tx, &point("items", present[i]))
                    .expect("query")
                    .row_count()
            }),
        ),
        (
            "index first entry of a category",
            present.len(),
            Box::new(|tx, i, _| {
                let def = tx.table_def(ITEMS).expect("def");
                let cols = [
                    nexdb_core::IndexColumn::of(&def, nexdb_core::ColumnId::new(1)),
                    nexdb_core::IndexColumn::of(&def, nexdb_core::ColumnId::ZERO),
                ];
                let range = nexdb_core::KeyRange::index(
                    &cols,
                    std::slice::from_ref(&categories[i]),
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Unbounded,
                )
                .expect("index range");
                let keep = nexdb_txn::IndexKeep::First { n: 1, tie: 1..2 };
                tx.index_range_keep(index, &range, &keep)
                    .expect("index read")
                    .len()
            }),
        ),
        (
            "query first entry of a category",
            present.len(),
            Box::new(|tx, i, _| {
                execute(tx, &first_of(&categories[i]))
                    .expect("query")
                    .row_count()
            }),
        ),
        (
            "plan only",
            present.len(),
            Box::new(|tx, i, _| {
                std::hint::black_box(
                    nexdb_query::plan(tx, &point("items", present[i])).expect("plan"),
                );
                0
            }),
        ),
        (
            "query point by key, plan + run",
            present.len(),
            Box::new(|tx, i, _| {
                let t = Instant::now();
                let plan = nexdb_query::plan(tx, &point("items", present[i])).expect("plan");
                let planned = t.elapsed();
                let t = Instant::now();
                let n = nexdb_query::run(tx, &plan).expect("run").row_count();
                split.borrow_mut().push((planned, t.elapsed()));
                n
            }),
        ),
        (
            COPY_KIND,
            present.len(),
            Box::new(|tx, i, _| {
                execute(tx, &point(COPY, present[i]))
                    .expect("query")
                    .row_count()
            }),
        ),
    ];
    let (mut cache, mut bloom) = ([[0u64; 2]; 2], [[0u64; 3]; 2]);
    assert_eq!(
        kinds.last().map(|k| k.0),
        Some(COPY_KIND),
        "the copy's kind runs last"
    );
    for (name, n, op) in &kinds {
        let copy_index = (*name == COPY_KIND).then(build_copy);
        let (cfg, executor) = config();
        let engine = Engine::open(vfs.clone(), cfg).expect("reopen");
        if let Some(i) = copy_index {
            assert!(
                engine.wait_for_index(i, engine.visible_ts(), Duration::from_secs(1_800)),
                "copy index attached after the reopen"
            );
        }
        if *name == "query first entry of a category" {
            // The ordered index answers it, as the comparison assumes (not timed).
            let tx = engine.begin_read_only();
            let (_, trace) = execute_traced(&tx, &first_of(&categories[0])).expect("query");
            assert!(
                trace.path == AccessPath::Index && !trace.fallback,
                "first entry not answered through items_category_id: {trace:?}"
            );
        }
        measure_kind(&engine, name, *n, op, rids, reports, &mut cache, &mut bloom);
        drop(engine);
        assert!(executor.panics().is_empty());
    }
    drop(kinds);
    let split = split.into_inner();
    let n = present.len();
    for (pass, r) in reports.iter_mut().enumerate() {
        let part = &split[pass * n..(pass + 1) * n];
        for (name, k) in [
            ("query point by key: plan", 0),
            ("query point by key: run", 1),
        ] {
            let lat: Vec<Duration> = part
                .iter()
                .map(|d| if k == 0 { d.0 } else { d.1 })
                .collect();
            r.reads.insert(
                name,
                ReadLine {
                    latency: [percentile(&lat, 50.0), percentile(&lat, 99.0)],
                    ops: n,
                    ..ReadLine::default()
                },
            );
        }
        let p50 = |k: &str| r.reads[k].latency[0];
        let vs = |q: &str, direct: &str| {
            let (a, b) = (p50(q), p50(direct));
            format!(
                "{q} {a:?} vs {direct} {b:?}: +{:?} ({:.2}x)",
                a.saturating_sub(b),
                a.as_secs_f64() / b.as_secs_f64().max(1e-12)
            )
        };
        println!(
            "fixed per-query cost ({}, p50): {}; {}; plan only {:?}; plan {:?} + run {:?}; {}",
            r.run,
            vs("query point by key", "point by key"),
            vs(
                "query first entry of a category",
                "index first entry of a category"
            ),
            p50("plan only"),
            p50("query point by key: plan"),
            p50("query point by key: run"),
            vs("query point by key, bitmap copy", "query point by key"),
        );
    }
}

/// One kind of [`lsm_reads`] on a freshly opened engine: a cold pass, then a warm one.
#[allow(clippy::too_many_arguments)]
fn measure_kind(
    engine: &Engine,
    name: &'static str,
    n: usize,
    op: &dyn Fn(&nexdb_txn::Txn<'_>, usize, &[nexdb_core::RowId]) -> usize,
    rids: &[nexdb_core::RowId],
    reports: &mut [ReadsReport; 2],
    cache_totals: &mut [[u64; 2]; 2],
    bloom_totals: &mut [[u64; 3]; 2],
) {
    for (pass, report) in reports.iter_mut().enumerate() {
        let tx = engine.begin_read_only();
        let before = cache_counters(engine);
        let decoded_before = engine.lsm_cache_stats().entry_values_decoded;
        let mut lat = Vec::with_capacity(n);
        let mut returned = 0;
        for i in 0..n {
            let t = Instant::now();
            returned += op(&tx, i, rids);
            lat.push(t.elapsed());
        }
        let after = cache_counters(engine);
        let d: [u64; 5] = std::array::from_fn(|k| after[k] - before[k]);
        let decoded = engine.lsm_cache_stats().entry_values_decoded - decoded_before;
        cache_totals[pass][0] += d[0];
        cache_totals[pass][1] += d[1];
        if name.starts_with("point by") && name.ends_with("key") {
            for k in 0..3 {
                bloom_totals[pass][k] += d[2 + k];
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let per = |x: u64| x as f64 / n as f64;
        #[allow(clippy::cast_precision_loss)]
        report.reads.insert(
            name,
            ReadLine {
                latency: [percentile(&lat, 50.0), percentile(&lat, 99.0)],
                ops: n,
                blocks_per_op: per(d[0] + d[1]),
                reads_per_op: per(d[1]),
                rows_per_op: returned as f64 / n as f64,
                bloom_per_op: [per(d[2]), per(d[3]), per(d[4])],
                values_decoded_per_op: per(decoded),
                cache_blocks: engine.lsm_cache_stats().blocks,
            },
        );
    }
}

/// The help path's tail (Phase 13b item 8, ADR 0014 amendment 12): single-row inserts into a
/// fresh LSM table **without an executor**, so stalled committers flush, compact and (once the
/// entry-less table has `l0_stop` uninstalled runs) checkpoint themselves. Returns `commit()`
/// p50 / p99 / p99.9 / max and counts for all commits, for commits that helped, and for
/// commits whose help ran a checkpoint, plus the storage counters.
///
/// # Panics
///
/// On engine errors.
pub fn help_tail(commits: usize, seed: u64) -> HelpTail {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(
        vfs,
        nexdb_txn::EngineConfig {
            row_storage: nexdb_txn::RowStorage::Lsm,
            ..engine_config(None)
        },
    )
    .expect("create");
    engine
        .create_table(crate::data::items_table())
        .expect("table");
    let zipf = Zipf::default();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (mut all, mut helped, mut checkpointed) = (Vec::new(), Vec::new(), Vec::new());
    let started = Instant::now();
    for id in 0..commits {
        let mut tx = engine.begin();
        tx.insert(
            ITEMS,
            gen_row(&mut rng, &zipf, i64::try_from(id).expect("id")),
        )
        .expect("insert");
        let before = engine.lsm_stats();
        let t = Instant::now();
        tx.commit().expect("commit");
        let d = t.elapsed();
        let after = engine.lsm_stats();
        all.push(d);
        if after.help_checkpoints > before.help_checkpoints {
            checkpointed.push(d);
        } else if after.help_calls > before.help_calls {
            helped.push(d);
        }
    }
    let q = |v: &mut Vec<Duration>| {
        v.sort_unstable();
        (
            [
                percentile(v, 50.0),
                percentile(v, 99.0),
                percentile(v, 99.9),
                v.last().copied().unwrap_or_default(),
            ],
            v.len(),
        )
    };
    let out = HelpTail {
        elapsed: started.elapsed(),
        all: q(&mut all),
        helped: q(&mut helped),
        helper_checkpoints: q(&mut checkpointed),
        stats: engine.lsm_stats(),
        status: engine.lsm_status(ITEMS).unwrap_or_default(),
    };
    println!("help tail: {out:#?}");
    out
}

/// [`help_tail`] results.
#[derive(Debug)]
pub struct HelpTail {
    /// Run time.
    pub elapsed: Duration,
    /// Every `commit()`: p50 / p99 / p99.9 / max and count.
    pub all: ([Duration; 4], usize),
    /// Commits that helped (no helper checkpoint).
    pub helped: ([Duration; 4], usize),
    /// Commits whose help ran a checkpoint (amendment 12).
    pub helper_checkpoints: ([Duration; 4], usize),
    /// Storage counters at the end.
    pub stats: nexdb_txn::LsmStats,
    /// The table's LSM status at the end.
    pub status: nexdb_txn::LsmStatus,
}

/// One side of [`column_scan`]: a table's storage, its shape after the settling, its bytes on
/// disk and the warm query times.
#[derive(Debug, Default)]
pub struct ColumnScanSide {
    /// `Column` (table-columns path) or `Lsm` (row path).
    pub storage: String,
    /// Runs per level of the row tree and of the key tree after the settling (the sources a
    /// scan merges: no memtable, no level-0 run).
    pub shape: ([usize; 7], [usize; 7]),
    /// Bytes of the row tree's runs and of both trees' runs.
    pub run_bytes: (u64, u64),
    /// Warm times of `SUM(value)`, `COUNT(*)` by `category`, `SUM(value) WHERE id < 100 000`.
    pub times: [Duration; 3],
    /// Per timed query: column blocks read, values decoded and values skipped (the column
    /// side; 0 on the row path).
    pub column_counters: [[u64; 3]; 3],
}

/// What [`column_scan`] measured (Phase 15 exit criterion 5).
#[derive(Debug, Default)]
pub struct ColumnScanReport {
    /// Rows loaded.
    pub rows: i64,
    /// The column table through the table-columns path.
    pub column: ColumnScanSide,
    /// The LSM table through the row path.
    pub row: ColumnScanSide,
    /// Column time / row time per query.
    pub ratios: [f64; 3],
    /// Column run bytes / row run bytes: the row tree, both trees.
    pub bytes_ratio: (f64, f64),
}

/// The three queries of [`column_scan`].
fn column_scan_queries() -> [Query; 3] {
    [
        Query::table("items").agg(sum("value")),
        Query::table("items")
            .group_by(["category"])
            .agg(count_star()),
        Query::table("items")
            .filter(col("id").lt(lit(Value::Int64(100_000))))
            .agg(sum("value")),
    ]
}

/// One side of [`column_scan`]: the L1 table loaded on `storage`, flushed and compacted until no
/// memtable and no level-0 run remain, then each query run once untimed and once timed (warm:
/// `SimVfs` keeps the files in memory, the block cache as the untimed run left it), forced to
/// `path`. Returns the side and the results (rows sorted).
fn column_scan_side(
    rows: i64,
    seed: u64,
    storage: nexdb_txn::RowStorage,
    path: AccessPath,
) -> (ColumnScanSide, Vec<Vec<Vec<Value>>>) {
    let vfs = Arc::new(SimVfs::new(seed));
    let executor = ThreadExecutor::new();
    let engine = Engine::create(
        vfs,
        nexdb_txn::EngineConfig {
            row_storage: storage,
            ..engine_config(Some(executor.clone()))
        },
    )
    .expect("create");
    engine
        .create_table(crate::data::items_table())
        .expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    drop(crate::data::load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    engine.gc();
    engine.checkpoint_flushing().expect("flushing checkpoint");
    engine.lsm_drain_level0(ITEMS).expect("level-0 drain");
    settle_storage(&engine);
    engine.checkpoint().expect("checkpoint");
    let status = engine.lsm_status(ITEMS).expect("an LSM table");
    assert_eq!(
        (
            status.active_since,
            status.frozen,
            status.row_runs[0],
            status.key_runs[0]
        ),
        (None, 0, 0, 0),
        "no memtable and no level-0 run: {status:?}"
    );
    let mut side = ColumnScanSide {
        storage: format!("{storage:?}"),
        shape: (status.row_runs, status.key_runs),
        run_bytes: (status.row_run_bytes, status.run_bytes),
        ..ColumnScanSide::default()
    };
    let tx = engine.begin_read_only();
    let mut results = Vec::new();
    let counters = |e: &Engine| {
        let s = e.lsm_stats();
        [
            s.column_blocks_read,
            s.column_values_decoded,
            s.column_values_skipped,
        ]
    };
    for (i, q) in column_scan_queries().into_iter().enumerate() {
        let q = q.force_access_path(path);
        let (_, trace) = execute_traced(&tx, &q).expect("untimed run");
        assert_eq!(trace.path, path, "{q:?}: {trace:?}");
        let before = counters(&engine);
        let started = Instant::now();
        let result = execute(&tx, &q).expect("timed run");
        side.times[i] = started.elapsed();
        let after = counters(&engine);
        side.column_counters[i] = std::array::from_fn(|j| after[j] - before[j]);
        let mut sorted = result.to_rows();
        sorted.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        results.push(sorted);
    }
    drop(tx);
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    (side, results)
}

/// The columnar-read measurement (Phase 15 exit criterion 5): the L1 table on a column table
/// through the table-columns path against the same data (the same seed) on an LSM table through
/// the row path; both answer alike.
///
/// # Panics
///
/// On engine errors, if the sides answer differently, or if a query is not answered by the
/// forced path.
pub fn column_scan(rows: i64, seed: u64) -> ColumnScanReport {
    let (column, a) = column_scan_side(
        rows,
        seed,
        nexdb_txn::RowStorage::Column,
        AccessPath::TableColumns,
    );
    let (row, b) = column_scan_side(rows, seed, nexdb_txn::RowStorage::Lsm, AccessPath::Row);
    assert_eq!(a, b, "the column and row paths answer alike");
    #[allow(clippy::cast_precision_loss)]
    let report = ColumnScanReport {
        rows,
        ratios: std::array::from_fn(|i| {
            column.times[i].as_secs_f64() / row.times[i].as_secs_f64().max(1e-9)
        }),
        bytes_ratio: (
            column.run_bytes.0 as f64 / row.run_bytes.0.max(1) as f64,
            column.run_bytes.1 as f64 / row.run_bytes.1.max(1) as f64,
        ),
        column,
        row,
    };
    println!("column-scan: {report:#?}");
    report
}

/// One side of [`drop_column`].
#[derive(Debug)]
pub struct DropColumnSide {
    /// `Lsm` or `Column`.
    pub storage: String,
    /// Row-tree bytes after the first rewrite (before the drop) and after the drop's rewrite.
    pub row_run_bytes: (u64, u64),
    /// After / before.
    pub ratio: f64,
    /// Puts in the row-tree runs holding a payload value before the drop (the check's
    /// baseline, expected > 0), puts after the drop's rewrite, and those still holding one
    /// (expected 0).
    pub puts: (usize, usize, usize),
    /// Time of the drop's rewrite (`lsm_compact_all`).
    pub rewrite: Duration,
}

/// The same forced rewrite before and after the drop (code review of item 5): a flushing
/// checkpoint, GC, the storage settled, `lsm_compact_all`, a checkpoint; returns the row-tree
/// bytes and the rewrite's time.
fn rewrite_settled(engine: &Engine) -> (u64, Duration) {
    engine.checkpoint_flushing().expect("flushing checkpoint");
    engine.gc();
    settle_storage(engine);
    let started = Instant::now();
    engine.lsm_compact_all(ITEMS).expect("rewrite");
    let took = started.elapsed();
    engine.checkpoint().expect("checkpoint");
    (
        engine
            .lsm_status(ITEMS)
            .expect("an LSM table")
            .row_run_bytes,
        took,
    )
}

/// The data-removal measurement (Phase 16 exit criterion 4): the L1 table loaded and rewritten
/// (`rewrite_settled`), its row-tree bytes; `DROP COLUMN payload` and the same rewrite, the
/// bytes after; the stored puts read back (with the engine dropped) before and after to check
/// that payload values existed and none is left. LSM and column tables, the same seed.
///
/// # Panics
///
/// On engine errors, a payload value left in a run, or no payload value before the drop.
pub fn drop_column(rows: i64, seed: u64) -> Vec<DropColumnSide> {
    let mut out = Vec::new();
    let payload = crate::data::items_table()
        .columns
        .iter()
        .position(|c| c.name == "payload")
        .expect("items has a payload column");
    let column = nexdb_core::ColumnId::new(u16::try_from(payload).expect("fits"));
    let holding = |rows: &[nexdb_core::Row]| {
        rows.iter()
            .filter(|r| r.values().get(payload).is_some_and(|v| *v != Value::Null))
            .count()
    };
    for storage in [nexdb_txn::RowStorage::Lsm, nexdb_txn::RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(seed));
        let shared: Arc<dyn nexdb_log::Vfs> = vfs.clone();
        let config = |executor: &Arc<ThreadExecutor>| nexdb_txn::EngineConfig {
            row_storage: storage,
            ..engine_config(Some(executor.clone()))
        };
        let executor = ThreadExecutor::new();
        let engine = Engine::create(shared.clone(), config(&executor)).expect("create");
        engine
            .create_table(crate::data::items_table())
            .expect("table");
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        drop(crate::data::load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
        let (before, _) = rewrite_settled(&engine);
        drop(engine);
        assert!(executor.panics().is_empty(), "{:?}", executor.panics());
        // Runs are read with no engine running (no install can retire them meanwhile).
        let baseline = holding(&nexdb_txn::testing::lsm_run_rows(&shared, ITEMS).expect("runs"));
        assert!(baseline > 0, "{storage:?}: payload values before the drop");
        let executor = ThreadExecutor::new();
        let engine = Engine::open(shared.clone(), config(&executor)).expect("reopen");
        engine.drop_column(ITEMS, column).expect("drop payload");
        let (after, rewrite) = rewrite_settled(&engine);
        drop(engine);
        assert!(executor.panics().is_empty(), "{:?}", executor.panics());
        let puts = nexdb_txn::testing::lsm_run_rows(&shared, ITEMS).expect("runs");
        let left = holding(&puts);
        assert_eq!(left, 0, "{storage:?}: payload values left in the runs");
        #[allow(clippy::cast_precision_loss)]
        out.push(DropColumnSide {
            storage: format!("{storage:?}"),
            row_run_bytes: (before, after),
            ratio: after as f64 / before.max(1) as f64,
            puts: (baseline, puts.len(), left),
            rewrite,
        });
    }
    println!("drop-column ({rows} rows, seed {seed}): {out:#?}");
    out
}

/// Phase 24 `facet-sel` (exit 3's selectivity sweep, V3 re-run): the sweep points, in per
/// cent of the table's rows. None lies on a fraction's boundary (spec review round 2, M2).
pub const FACET_SEL_POINTS: [f64; 7] = [0.1, 1.0, 3.0, 7.0, 15.0, 25.0, 50.0];

/// Values of `f`, the counted column of [`facet_sel`]'s tables.
const FACET_SEL_COUNTED: i64 = 20;

/// Phase 25b (decision 15(b)): the kind of `facet-sel`'s `sel_proj`, a row table without its
/// projection, loaded and compacted but not swept.
const SEL_PROJ_KIND: &str = "row (sel_proj, not swept)";

/// One measured point of [`facet_sel`]: a table, a sweep, a selectivity, and each path's
/// median and fastest time over the iterations.
#[derive(Clone, Debug)]
pub struct FacetSelPoint {
    /// `row` (LSM row table, gated) or `column` (column-primary, gated). Phase 25b (decision
    /// 15(b)): `sel_proj`'s `row+projection` points are dropped.
    pub table: &'static str,
    /// `lookup`, `counts` (no residual) or `counts+residual` (an unindexed column keeping
    /// half the rows).
    pub sweep: &'static str,
    /// The point, per cent of the rows.
    pub target: f64,
    /// Rows the bitmap condition selects (its index's count of the value).
    pub selected: usize,
    /// Per path (`bitmap` or `fetch`, `scan`, `auto`): p50 and min over the iterations.
    pub times: Vec<(&'static str, [Duration; 2])>,
    /// Per path, per timed pass: block-cache misses (blocks read from the `Vfs`) and values
    /// decoded (entries blocks and column blocks), for the report.
    pub work: Vec<(&'static str, [f64; 2])>,
    /// Result rows of the query (equal on every path; checked): a facet query's `matched`
    /// and its counted values.
    pub result_rows: usize,
    /// Item 9: the path the automatic choice took (`Trace::path`, or the facet path).
    pub auto_path: String,
    /// Item 9: what the automatic choice's estimate costs, per call (none on the `counts`
    /// sweep, whose `Bitmap` path does not estimate).
    pub estimate: Option<Duration>,
    /// Phase 24b (review of items 9–10, L3): the table's bitmap indexes as their position
    /// counts (`[1, 1, 1]` for three single-column indexes, `[3]` with `--multi`).
    pub bitmap_positions: Vec<usize>,
    /// Phase 25 (item A0, decision 17): compactions installed by the table's
    /// `lsm_compact_all` after the load (0 for `row`, which is not compacted).
    pub compactions_after_load: u64,
}

impl FacetSelPoint {
    /// The p50 of `path`.
    pub fn p50(&self, path: &str) -> Option<Duration> {
        self.times
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, t)| t[0])
    }

    /// The automatic choice's p50 over the fastest forced path's (exit 3's 1.25 × gate).
    pub fn auto_ratio(&self) -> f64 {
        let fastest = self.p50(self.times[0].0).min(self.p50("scan"));
        self.p50("auto").unwrap_or_default().as_secs_f64()
            / fastest.unwrap_or_default().as_secs_f64().max(1e-12)
    }
}

/// `sel_<kind>(id Int64 PK, sel Int64, half Int64, f Int64, r Int64, pad Text)`.
fn facet_sel_table(name: &str) -> nexdb_core::TableDefInput {
    let col = |name: &str, data_type| nexdb_core::ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    nexdb_core::TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("id", DataType::Int64),
            col("sel", DataType::Int64),
            col("half", DataType::Int64),
            col("f", DataType::Int64),
            col("r", DataType::Int64),
            col("pad", DataType::Text),
        ],
        primary_key: vec![nexdb_core::ColumnId::ZERO],
    }
}

/// Phase 24 item 0b (exit 3, "Measurement"): the selectivity sweep `facet-sel`, on `SimVfs`.
///
/// Three tables of `rows` rows each in one LSM engine: `sel_row`, a row table (gated; the
/// alternative is the row scan), `sel_proj`, the same row table (Phase 25b, decision 15(b):
/// without its projection, loaded, indexed and compacted as before so the shared cache sees
/// the same tables, but not swept), and `sel_col`, a column-primary table (gated; the
/// alternative is the table-columns scan).
/// Each has bitmap indexes on `sel` (value `k` selects [`FACET_SEL_POINTS`]`[k]` per cent of
/// the rows for the first six points, value 6 the rest), on `half` (0 or 1, the 50 % point)
/// and on the counted column `f` (20 values); `r` (0 or 1) is unindexed, for the residual.
/// Values are drawn independently per row, so a value's rows are scattered over the table.
///
/// Three sweeps per table and point, each with two forced paths and the automatic choice: one
/// untimed pass per path (whose results must be equal), then per path a warm-up pass and
/// `iterations` timed passes back to back. The lookup (`SELECT id, f WHERE cond`) through the
/// planner: `bitmap` (`AccessPath::Index`), `scan` (the table's alternative) and `auto`. Item
/// 9: the counts without a residual (`nexdb_query::facets` counting `f` under `cond`):
/// `bitmap` (`FacetPath::Bitmap`), `scan` (`FacetPath::Scan`) and `auto`; the counts with the
/// residual `r = 0`: `fetch` (`FacetPath::Fetch`), `scan` and `auto` (item 0b measured both
/// counts sweeps as the group-by query on the planner's forced paths). Each line also gives
/// the automatic choice's path, what its estimate costs per call and its p50 over the fastest
/// forced path's (exit 3's 1.25 × gate). Prints one line per point and each sweep's crossover,
/// and returns the points.
///
/// Phase 24b item 0 (exit 6): a timed pass times the engine call only (`execute_traced` or
/// `nexdb_query::facets`); the conversion of the answer to rows and the result check are
/// outside it ([`facet_sel_conversions`]). `multi` (`--multi`) builds each table's `sel`,
/// `half` and `f` as one three-position index (Phase 24b item 10) instead of three
/// single-column indexes; the sweeps address its positions.
///
/// # Errors
///
/// None at present (the `Result` kept from the build that refused `multi`).
///
/// # Panics
///
/// On engine errors, if the paths answer differently, or if a query is not answered by its
/// forced path.
#[allow(clippy::too_many_lines)]
pub fn facet_sel(
    rows: i64,
    iterations: usize,
    seed: u64,
    multi: bool,
) -> nexdb_core::Result<Vec<FacetSelPoint>> {
    use nexdb_core::ColumnId;
    use nexdb_txn::IndexColumn;
    const TABLES: [(&str, &str); 3] = [
        ("row", "sel_row"),
        (SEL_PROJ_KIND, "sel_proj"),
        ("column", "sel_col"),
    ];
    let executor = ThreadExecutor::new();
    let engine = Engine::create(
        Arc::new(SimVfs::new(seed)),
        nexdb_txn::EngineConfig {
            row_storage: nexdb_txn::RowStorage::Lsm,
            column_primary_tables: vec!["sel_col".to_owned()],
            ..engine_config(Some(executor.clone()))
        },
    )
    .expect("create");
    // Cumulative shares of `sel`'s values 0..=5; value 6 takes the rest.
    let mut bounds = Vec::new();
    let mut acc = 0.0;
    for p in &FACET_SEL_POINTS[..6] {
        acc += p / 100.0;
        bounds.push(acc);
    }
    let started = Instant::now();
    let mut tables = Vec::new();
    for (kind, name) in TABLES {
        let (t, _) = engine.create_table(facet_sel_table(name)).expect("table");
        // The same rows in every table.
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for start in (0..rows).step_by(1_000) {
            let mut tx = engine.begin();
            for id in start..(start + 1_000).min(rows) {
                let u: f64 = rng.random();
                #[allow(clippy::cast_possible_wrap)]
                let sel = bounds.partition_point(|b| *b <= u) as i64;
                let row = nexdb_core::Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(sel),
                    Value::Int64(rng.random_range(0..2)),
                    Value::Int64(rng.random_range(0..FACET_SEL_COUNTED)),
                    Value::Int64(rng.random_range(0..2)),
                    Value::text(&format!("row {id:>9} of the sweep")),
                ]);
                tx.insert(t, row).expect("insert");
            }
            tx.commit().expect("load commit");
        }
        let index = |column: &str, c: u16| -> IndexColumn {
            engine
                .create_index(&format!("{name}_{column}"), t, ColumnId::new(c))
                .expect("bitmap index")
                .0
                .into()
        };
        // Phase 24b item 10: `--multi`, one three-position index (positions 0, 1, 2).
        let (sel, half, f) = if multi {
            let positions: Vec<nexdb_core::BitmapColumn> = (1..=3)
                .map(|c| nexdb_core::BitmapColumn::plain(ColumnId::new(c)))
                .collect();
            let (i, _) = engine
                .create_bitmap_index(&format!("{name}_facets"), t, &positions)
                .expect("three-position bitmap index");
            (
                IndexColumn::new(i, 0),
                IndexColumn::new(i, 1),
                IndexColumn::new(i, 2),
            )
        } else {
            (index("sel", 1), index("half", 2), index("f", 3))
        };
        tables.push((kind, name, t, sel, half, f));
    }
    let wait = Duration::from_secs(1_800);
    let ts = engine.visible_ts();
    for (_, _, _, sel, half, f) in &tables {
        for i in [sel, half, f] {
            assert!(engine.wait_for_index(i.index, ts, wait), "index attached");
        }
    }
    // As `column_scan_side`: the flushing checkpoint installs the runs, then level 0 drains.
    engine.gc();
    engine.checkpoint_flushing().expect("checkpoint");
    for (_, _, t, ..) in &tables {
        engine.lsm_drain_level0(*t).expect("level-0 drain");
    }
    settle_storage(&engine);
    engine.checkpoint_flushing().expect("checkpoint");
    // Phase 25 (item A0, decision 17; finding R2-H2): `sel_col` and `sel_proj`'s row tree are
    // rewritten once (`lsm_compact_all`: every run into level 1 and below), in pre and post,
    // so post's `sel_col` reads deep groups and pre a settled Phase 15 layout; `sel_row` stays
    // as Phase 24b measured it (row 27(b)'s repeat).
    let mut compacted: Vec<(&str, u64)> = Vec::new();
    for (kind, name, t, ..) in &tables {
        if *kind != "row" {
            let before = engine.lsm_stats().compactions;
            engine.lsm_compact_all(*t).expect("compact all");
            compacted.push((*kind, engine.lsm_stats().compactions - before));
            println!(
                "facet-sel: {name} compacted (lsm_compact_all); group-size histogram (entries 2^k..2^(k+1), k = 0..): {:?}",
                engine.lsm_group_histogram(*t).unwrap_or_default()
            );
        }
    }
    engine.checkpoint_flushing().expect("checkpoint");
    println!(
        "facet-sel: {} tables of {rows} rows loaded, indexed and settled in {:?}",
        tables.len(),
        started.elapsed()
    );
    println!(
        "facet-sel timing: the engine call only (execute_traced or nexdb_query::facets); the conversion to rows and the result check are untimed (Phase 24b item 0); variant: {}",
        if multi {
            "one three-position index per table (--multi)"
        } else {
            "three single-column indexes per table"
        }
    );
    // Review of items 0a–0b: each table's size against the block cache (whose unit is a
    // run's data block), so the misses the lines report can be read against it.
    let cache_bytes = crate::workload::bench_lsm().cache_bytes();
    for (kind, name, t, ..) in &tables {
        let status = engine.lsm_status(*t).unwrap_or_default();
        #[allow(clippy::cast_precision_loss)]
        let avg = status.row_run_bytes as f64 / status.row_blocks.max(1) as f64;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let capacity = (cache_bytes as f64 / avg.max(1.0)) as u64;
        println!(
            "facet-sel table={kind} ({name}): {} row-tree blocks, {} run bytes, average block {avg:.0} bytes; block cache {cache_bytes} bytes = about {capacity} such blocks",
            status.row_blocks, status.row_run_bytes,
        );
    }
    let mut points = Vec::new();
    let tx = engine.begin_read_only();
    for (kind, name, t, sel, half, f) in &tables {
        if *kind == SEL_PROJ_KIND {
            continue; // Phase 25b (decision 15(b)): not swept
        }
        let scan_path = match *kind {
            "row" => AccessPath::Row,
            _ => AccessPath::TableColumns,
        };
        // Phase 24b item 10: by position (the one-index `facet_counts` reads position 0).
        let cardinality = |i: IndexColumn, v: i64| {
            tx.facet_counts_filtered(&nexdb_txn::FacetRequest {
                table: *t,
                filters: Vec::new(),
                selections: Vec::new(),
                counts: vec![i],
            })
            .expect("counts")
            .columns
            .remove(0)
            .into_iter()
            .find(|(value, _)| *value == Value::Int64(v))
            .map_or(0, |(_, n)| n)
        };
        for (k, target) in FACET_SEL_POINTS.iter().enumerate() {
            #[allow(clippy::cast_possible_wrap)]
            let (column, index, value) = if k < 6 {
                ("sel", *sel, k as i64)
            } else {
                ("half", *half, 0)
            };
            let selected = cardinality(index, value);
            let cond = col(column).eq(lit(value));
            let condition =
                nexdb_txn::FacetSelect::new(index.index, index.position, vec![Value::Int64(value)]);
            // Item 9: the lookup through the planner (forced paths and the automatic choice),
            // the counts and the counts with the residual through `nexdb_query::facets`.
            let counts = FacetQuery::table(name).filter(cond.clone()).count("f");
            let sweeps = [
                (
                    "lookup",
                    SelQuery::Lookup(Query::table(name).filter(cond.clone()).select(["id", "f"])),
                    // The planner's estimate: one condition's `bitmap_estimate`.
                    Some(SelEstimate::Scan(nexdb_txn::BitmapScan {
                        table: *t,
                        conds: vec![condition.clone()],
                    })),
                ),
                ("counts", SelQuery::Facets(counts.clone()), None),
                (
                    "counts+residual",
                    SelQuery::Facets(counts.filter(col("r").eq(lit(0_i64)))),
                    // The `Fetch` path's estimate.
                    Some(SelEstimate::Request(nexdb_txn::FacetRequest {
                        table: *t,
                        filters: vec![condition.clone()],
                        selections: Vec::new(),
                        counts: vec![*f],
                    })),
                ),
            ];
            for (sweep, q, estimate) in sweeps {
                let paths: [(&'static str, SelPath); 3] = match &q {
                    SelQuery::Lookup(_) => [
                        ("bitmap", SelPath::Query(Some(AccessPath::Index))),
                        ("scan", SelPath::Query(Some(scan_path))),
                        ("auto", SelPath::Query(None)),
                    ],
                    SelQuery::Facets(_) if sweep == "counts" => [
                        ("bitmap", SelPath::Facets(Some(FacetPath::Bitmap))),
                        ("scan", SelPath::Facets(Some(FacetPath::Scan))),
                        ("auto", SelPath::Facets(None)),
                    ],
                    SelQuery::Facets(_) => [
                        ("fetch", SelPath::Facets(Some(FacetPath::Fetch))),
                        ("scan", SelPath::Facets(Some(FacetPath::Scan))),
                        ("auto", SelPath::Facets(None)),
                    ],
                };
                let mut result_rows = 0;
                let mut auto_path = String::new();
                let mut expected: Option<Vec<Vec<Value>>> = None;
                // Untimed, the scan first: the passes below start from the index path's blocks.
                for k in [1, 0, 2] {
                    let (label, path) = &paths[k];
                    let answer = q.checked(&tx, *path);
                    if *label == "auto" {
                        auto_path = answer.path();
                    }
                    let mut got = answer.into_rows();
                    got.sort();
                    result_rows = got.len();
                    match &expected {
                        None => expected = Some(got),
                        Some(want) => assert_eq!(&got, want, "{name} {sweep} {target}% {label}"),
                    }
                }
                // Warm figures (the cost model's). Item 9: the automatic choice alternates pass
                // by pass with the forced path it takes (its partner), after a warm-up pass
                // each, so neither gains from running second or from the other forced path's
                // cache state. When it takes the index path, the scan's warm-up and passes
                // come after, back to back, so the scan does not evict the blocks the index
                // path's fetches read (item 0b's timing choice); when it takes the scan, the
                // index path's passes come first, back to back.
                let work_now = || {
                    let c = engine.lsm_cache_stats();
                    let l = engine.lsm_stats();
                    [c.misses, c.entry_values_decoded + l.column_values_decoded]
                };
                let mut samples: Vec<Vec<Duration>> = vec![Vec::new(); paths.len()];
                let mut totals = vec![[0_u64; 2]; paths.len()];
                // Phase 24b item 0 (exit 6): only the engine call is timed; the path checks
                // (forced path without a fallback, the automatic choice's path equal to the
                // check pass's) run after it, and the answer is dropped unconverted.
                let mut timed = |k: usize| {
                    let before = work_now();
                    let (elapsed, answer) = q.timed(&tx, paths[k].1);
                    samples[k].push(elapsed);
                    answer.check(paths[k].1);
                    if k == 2 {
                        assert_eq!(answer.path(), auto_path, "{name} {sweep} {target}% auto");
                    }
                    drop(std::hint::black_box(answer));
                    let after = work_now();
                    for (total, (a, b)) in totals[k].iter_mut().zip(after.iter().zip(before)) {
                        *total += a - b;
                    }
                };
                let took_scan = matches!(
                    auto_path.as_str(),
                    "Scan" | "Row" | "Column" | "TableColumns"
                );
                let (partner, other) = if took_scan { (1, 0) } else { (0, 1) };
                let alone = |timed: &mut dyn FnMut(usize)| {
                    std::hint::black_box(q.timed(&tx, paths[other].1));
                    for _ in 0..iterations {
                        timed(other);
                    }
                };
                if took_scan {
                    alone(&mut timed);
                }
                for k in [partner, 2] {
                    std::hint::black_box(q.timed(&tx, paths[k].1));
                }
                for _ in 0..iterations {
                    timed(partner);
                    timed(2);
                }
                if !took_scan {
                    alone(&mut timed);
                }
                #[allow(clippy::cast_precision_loss)]
                let work: Vec<(&'static str, [f64; 2])> = paths
                    .iter()
                    .zip(&totals)
                    .map(|((label, _), t)| {
                        let per = |x: u64| x as f64 / iterations.max(1) as f64;
                        (*label, [per(t[0]), per(t[1])])
                    })
                    .collect();
                let times: Vec<(&'static str, [Duration; 2])> = paths
                    .iter()
                    .zip(&samples)
                    .map(|((p, _), s)| {
                        (*p, [median(s), s.iter().min().copied().unwrap_or_default()])
                    })
                    .collect();
                // What the automatic choice pays for its estimate: the mean of 1 000 calls.
                let estimate = estimate.map(|e| {
                    const CALLS: u32 = 1_000;
                    let started = Instant::now();
                    for _ in 0..CALLS {
                        std::hint::black_box(e.run(&tx));
                    }
                    started.elapsed() / CALLS
                });
                let point = FacetSelPoint {
                    table: kind,
                    sweep,
                    target: *target,
                    selected,
                    times,
                    work,
                    result_rows,
                    auto_path,
                    estimate,
                    bitmap_positions: tx
                        .indexes_of(*t)
                        .iter()
                        .filter(|i| !i.is_ordered())
                        .map(|i| i.bitmap_positions().len())
                        .collect(),
                    compactions_after_load: compacted
                        .iter()
                        .find(|(k, _)| *k == *kind)
                        .map_or(0, |(_, n)| *n),
                };
                #[allow(clippy::cast_precision_loss)]
                let share = selected as f64 * 100.0 / rows as f64;
                let line: Vec<String> = point
                    .times
                    .iter()
                    .zip(&point.work)
                    .map(|((p, t), (_, w))| {
                        format!(
                            "{p} p50 {:?} min {:?} misses {:.0} decoded {:.0}",
                            t[0], t[1], w[0], w[1]
                        )
                    })
                    .collect();
                let index_path = point.times[0].0;
                let ratio = |a: Option<Duration>, b: Option<Duration>| {
                    a.unwrap_or_default().as_secs_f64()
                        / b.unwrap_or_default().as_secs_f64().max(1e-12)
                };
                let auto_ratio = point.auto_ratio();
                // Review of items 9–10 (M3): the forced path the automatic choice took (its
                // timing partner) against the other forced path.
                let (partner, other) = if took_scan {
                    ("scan", index_path)
                } else {
                    (index_path, "scan")
                };
                println!(
                    "facet-sel table={kind} sweep={sweep} point={target}% selected={selected} ({share:.3}%): {}; {index_path}/scan {:.3}x; auto path {} estimate {}; partner/other {partner}/{other} {:.3}x; auto/fastest {auto_ratio:.3}x{}",
                    line.join(", "),
                    ratio(point.p50(index_path), point.p50("scan")),
                    point.auto_path,
                    point
                        .estimate
                        .map_or("none".to_owned(), |d| format!("{d:?}")),
                    ratio(point.p50(partner), point.p50(other)),
                    if auto_ratio <= 1.25 {
                        ""
                    } else {
                        " ABOVE 1.25x"
                    },
                );
                points.push(point);
            }
        }
        // What the cache holds after the table's sweeps: its charge per held block against
        // the run blocks' file bytes above (review of items 0a–0b).
        let c = engine.lsm_cache_stats();
        #[allow(clippy::cast_precision_loss)]
        let charge = c.bytes as f64 / c.blocks.max(1) as f64;
        println!(
            "facet-sel cache after table={kind}: {} blocks held, {} bytes ({charge:.0} bytes a block), {} evictions and {} misses so far",
            c.blocks, c.bytes, c.evictions, c.misses,
        );
    }
    drop(tx);
    // Each sweep's crossover between the forced paths: the last point where the bitmap (or
    // fetch) path is faster and the first where the scan is.
    for (kind, ..) in tables.iter().filter(|(kind, ..)| *kind != SEL_PROJ_KIND) {
        for sweep in ["lookup", "counts", "counts+residual"] {
            let of: Vec<&FacetSelPoint> = points
                .iter()
                .filter(|p| p.table == *kind && p.sweep == sweep)
                .collect();
            let index_path = of.first().map_or("bitmap", |p| p.times[0].0);
            let faster = |p: &&&FacetSelPoint| p.p50(index_path) <= p.p50("scan");
            let last_bitmap = of.iter().rev().find(faster).map(|p| p.target);
            let first_scan = of.iter().find(|p| !faster(p)).map(|p| p.target);
            // Monotonic: every point where the bitmap path is faster lies before every point
            // where the scan is; otherwise the whole sequence is printed (review of 0a–0b).
            let monotonic = match (last_bitmap, first_scan) {
                (Some(b), Some(s)) => b < s,
                _ => true,
            };
            let sequence = if monotonic {
                String::new()
            } else {
                let points: Vec<String> = of
                    .iter()
                    .map(|p| {
                        let who = if faster(&p) { index_path } else { "scan" };
                        format!("{}% {who}", p.target)
                    })
                    .collect();
                format!(
                    "; NOT MONOTONIC, faster path per point: {}",
                    points.join(", ")
                )
            };
            let above: Vec<String> = of
                .iter()
                .filter(|p| p.auto_ratio() > 1.25)
                .map(|p| format!("{}% ({:.3}x)", p.target, p.auto_ratio()))
                .collect();
            println!(
                "facet-sel crossover table={kind} sweep={sweep}: {index_path} faster through {}, scan faster from {}{sequence}; auto above 1.25x the fastest at: {}",
                last_bitmap.map_or("none".to_owned(), |t| format!("{t}%")),
                first_scan.map_or("none".to_owned(), |t| format!("{t}%")),
                if above.is_empty() {
                    "none".to_owned()
                } else {
                    above.join(", ")
                },
            );
        }
    }
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    Ok(points)
}

/// A [`facet_sel`] sweep's query: a planner query (the lookup) or a facet query.
enum SelQuery {
    Lookup(Query),
    Facets(FacetQuery),
}

/// A [`facet_sel`] path: forced (or automatic, `None`) planner or facet path.
#[derive(Clone, Copy)]
enum SelPath {
    Query(Option<AccessPath>),
    Facets(Option<FacetPath>),
}

/// A [`facet_sel`] query's answer as the engine returned it, before any conversion: the
/// planner's `ResultSet` and trace, or the facet counts and path.
enum SelAnswer {
    Lookup(nexdb_core::query::ResultSet, nexdb_query::Trace),
    Facets(nexdb_txn::FacetCounts, FacetPath),
}

/// Phase 24b item 0 (exit 6): `SelAnswer::into_rows` conversions, which the timed passes never
/// make (the test checks the count).
static SEL_CONVERSIONS: AtomicU64 = AtomicU64::new(0);

/// `SelAnswer::into_rows` conversions so far in this process (Phase 24b item 0: only the
/// untimed result checks convert, three per sweep and point).
pub fn facet_sel_conversions() -> u64 {
    SEL_CONVERSIONS.load(Ordering::Relaxed)
}

impl SelQuery {
    /// Runs the query on `path` and times only the engine call (Phase 24b item 0, exit 6:
    /// `execute_traced` or `nexdb_query::facets`; no conversion and no check in the timed
    /// span): the elapsed time and the answer.
    fn timed(&self, tx: &nexdb_txn::Txn<'_>, path: SelPath) -> (Duration, SelAnswer) {
        match (self, path) {
            (Self::Lookup(q), SelPath::Query(force)) => {
                let mut q = q.clone();
                q.force = force;
                let t = Instant::now();
                let answer = execute_traced(tx, &q);
                let elapsed = t.elapsed();
                let (result, trace) = answer.expect("lookup");
                (elapsed, SelAnswer::Lookup(result, trace))
            }
            (Self::Facets(q), SelPath::Facets(force)) => {
                let mut q = q.clone();
                q.force = force;
                let t = Instant::now();
                let answer = nexdb_query::facets(tx, &q);
                let elapsed = t.elapsed();
                let (counts, answered) = answer.expect("facets");
                (elapsed, SelAnswer::Facets(counts, answered))
            }
            _ => unreachable!("a sweep's paths match its query"),
        }
    }

    /// Runs the query on `path` untimed and checks the path: a forced path must answer
    /// without a fallback; an automatic plan must not fall back. Returns the answer.
    fn checked(&self, tx: &nexdb_txn::Txn<'_>, path: SelPath) -> SelAnswer {
        let (_, answer) = self.timed(tx, path);
        answer.check(path);
        answer
    }
}

impl SelAnswer {
    /// The path check of [`SelQuery::checked`].
    fn check(&self, path: SelPath) {
        match (self, path) {
            (Self::Lookup(_, trace), SelPath::Query(force)) => assert!(
                force.is_none_or(|f| f == trace.path) && !trace.fallback,
                "{force:?}: {trace:?}"
            ),
            (Self::Facets(_, answered), SelPath::Facets(force)) => assert!(
                force.is_none_or(|f| f == *answered),
                "{force:?}: {answered:?}"
            ),
            _ => unreachable!("a sweep's paths match its query"),
        }
    }

    /// The path that answered.
    fn path(&self) -> String {
        match self {
            Self::Lookup(_, trace) => format!("{:?}", trace.path),
            Self::Facets(_, answered) => format!("{answered:?}"),
        }
    }

    /// The result as rows (a facet query's `matched`, then per counted value `(value,
    /// rows)`), counted in [`facet_sel_conversions`]. Never inside a timed span.
    fn into_rows(self) -> Vec<Vec<Value>> {
        SEL_CONVERSIONS.fetch_add(1, Ordering::Relaxed);
        match self {
            Self::Lookup(result, _) => result.to_rows(),
            Self::Facets(counts, _) => {
                let mut rows = vec![vec![Value::Int64(
                    i64::try_from(counts.matched).expect("fits"),
                )]];
                for (v, n) in counts.columns.into_iter().flatten() {
                    rows.push(vec![v, Value::Int64(i64::try_from(n).expect("fits"))]);
                }
                rows
            }
        }
    }
}

/// The estimate the automatic choice of a [`facet_sel`] sweep makes.
enum SelEstimate {
    /// The planner's selectivity rule (`Txn::bitmap_estimate`).
    Scan(nexdb_txn::BitmapScan),
    /// The `Fetch` facet path's rule (`Txn::facet_candidates_estimate`).
    Request(nexdb_txn::FacetRequest),
}

impl SelEstimate {
    fn run(&self, tx: &nexdb_txn::Txn<'_>) -> Option<nexdb_txn::Estimate> {
        match self {
            Self::Scan(s) => tx.bitmap_estimate(s),
            Self::Request(r) => tx.facet_candidates_estimate(r),
        }
    }
}
