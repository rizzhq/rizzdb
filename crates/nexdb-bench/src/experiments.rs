//! The measurement runs (Phase 7 spec, "Runs", "Measurements", "Value hypotheses"). Each
//! function prints its numbers and returns them; thresholds are applied by the caller.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query, col, count_star, lit, sum};
use nexdb_core::{ColumnVec, DataType, Timestamp, Value};
use nexdb_log::SimVfs;
use nexdb_query::execute;
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, ThreadExecutor};
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::workload::{INDEX, PROJECTION, engine_config, setup};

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

/// Requests a compaction and runs maintenance until it finished.
fn compact_now(engine: &Engine) {
    let before = engine
        .projection_stats()
        .compactions
        .load(Ordering::Relaxed);
    engine.compact(PROJECTION);
    while engine
        .projection_stats()
        .compactions
        .load(Ordering::Relaxed)
        == before
    {
        engine.maintain();
    }
}

/// Updates `n` distinct random rows' `value` in 1 000-row commits (updates only).
fn update_distinct(engine: &Engine, rows: i64, n: usize, rng: &mut ChaCha8Rng) {
    let mut ids: Vec<i64> = (0..rows).collect();
    ids.shuffle(rng);
    for chunk in ids[..n].chunks(1_000) {
        let mut tx = engine.begin();
        for key in chunk {
            let (rid, old) = tx
                .get_by_pk(ITEMS, &Value::Int64(*key))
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

/// V1 result for one delta fraction.
#[derive(Debug, Clone)]
pub struct V1Point {
    /// Requested fraction of rows in the delta, percent.
    pub fraction: f64,
    /// Achieved delta rows.
    pub delta_rows: usize,
    /// Median row-path time.
    pub row: Duration,
    /// Median column-path time.
    pub column: Duration,
}

impl V1Point {
    /// Row time / column time.
    pub fn speedup(&self) -> f64 {
        self.row.as_secs_f64() / self.column.as_secs_f64()
    }
}

/// V1: `SUM(value) GROUP BY category`, forced row vs forced column, at delta fractions.
pub fn v1(rows: i64, seed: u64) -> (Vec<V1Point>, Duration, Duration) {
    let engine = Engine::create(Arc::new(SimVfs::new(seed)), engine_config(None)).expect("create");
    // Checks every committed record (Phase 10 spec, "Shadow validator"), drained after each
    // write phase so its queue does not grow inside the commit section.
    let mut validator = ShadowValidator::attach(&engine).expect("shadow validator");
    setup(&engine, rows, seed);
    validator.drain();
    let mut rng = ChaCha8Rng::seed_from_u64(seed + 1);
    let q = Query::table("items")
        .group_by(["category"])
        .agg(sum("value"));
    let mut points = Vec::new();
    for fraction in [0.0, 1.0, 5.0, 20.0] {
        compact_now(&engine);
        engine.gc();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let n = (rows as f64 * fraction / 100.0) as usize;
        update_distinct(&engine, rows, n, &mut rng);
        validator.drain();
        assert!(engine.wait_for_coverage(
            PROJECTION,
            engine.visible_ts(),
            Duration::from_secs(600)
        ));
        engine.gc();
        let delta_rows = engine.projection_delta_len(PROJECTION).expect("projection");
        assert_eq!(delta_rows, n, "achieved delta fraction");
        let view = engine.read_at(engine.visible_ts()).expect("pin");
        let rq = q.clone().force_access_path(AccessPath::Row);
        let cq = q.clone().force_access_path(AccessPath::Column);
        assert_eq!(execute(&view, &rq), execute(&view, &cq), "paths agree");
        let (row, column) = interleaved(
            9,
            || {
                execute(&view, &rq).expect("row");
            },
            || {
                execute(&view, &cq).expect("column");
            },
        );
        let point = V1Point {
            fraction,
            delta_rows,
            row,
            column,
        };
        println!(
            "V1 delta {fraction:>4}% ({delta_rows} rows): row {row:?}, column {column:?}, speedup {:.2}x",
            point.speedup()
        );
        points.push(point);
    }
    // Reported only: segment decode + aggregate directly on the column API, twice. The
    // Phase 7 method materializes a `Value` per cell; the typed one (Phase 7b) decodes blocks
    // into typed columns and sums per dictionary code, a lower bound for the representation.
    let tx = engine.begin();
    let projected: Vec<_> = tx
        .scan(ITEMS)
        .expect("scan")
        .into_iter()
        .map(|(id, row)| (id, row.values()[..3].to_vec()))
        .collect();
    let segment = nexdb_column::Segment::build(
        engine.visible_ts(),
        &[DataType::Int64, DataType::Text, DataType::Int64],
        nexdb_column::BLOCK_ROWS,
        projected,
    );
    let t = Instant::now();
    let mut sums: BTreeMap<Value, i64> = BTreeMap::new();
    for i in 0..segment.len() {
        if let Value::Int64(v) = segment.value(2, i) {
            *sums.entry(segment.value(1, i)).or_default() += v;
        }
    }
    let micro = t.elapsed();
    let groups = sums.len();
    let t = Instant::now();
    let mut categories = segment.empty_column(1, segment.len());
    let mut values = segment.empty_column(2, segment.len());
    for b in 0..segment.block_count() {
        let keep = vec![true; segment.block(b).len()];
        segment.decode(1, b, &keep, &mut categories);
        segment.decode(2, b, &keep, &mut values);
    }
    let (ColumnVec::Dict(codes), ColumnVec::Int64(v)) = (&categories.data, &values.data) else {
        unreachable!("text decodes to codes, Int64 to i64")
    };
    let mut by_code = vec![0i64; codes.code_count()];
    for i in 0..v.len() {
        if values.validity[i] && categories.validity[i] {
            by_code[codes.codes[i] as usize] += v[i];
        }
    }
    std::hint::black_box(&by_code);
    let typed = t.elapsed();
    println!(
        "V1 micro: segment decode + group sum over {} rows: values {micro:?}, typed {typed:?} ({groups} groups)",
        segment.len(),
    );
    (points, micro, typed)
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
}

/// V3: `category = c` lookups and counts, forced index vs forced column.
pub fn v3(rows: i64, seed: u64) -> Vec<V3Point> {
    let engine = Engine::create(Arc::new(SimVfs::new(seed)), engine_config(None)).expect("create");
    // Checks every committed record (Phase 10 spec, "Shadow validator"); V3 writes only in
    // `setup`, so one drain after it empties the queue.
    let mut validator = ShadowValidator::attach(&engine).expect("shadow validator");
    setup(&engine, rows, seed);
    validator.drain();
    let view = engine.read_at(engine.visible_ts()).expect("pin");
    let counts = execute(
        &view,
        &Query::table("items")
            .group_by(["category"])
            .agg(count_star())
            .force_access_path(AccessPath::Column),
    )
    .expect("counts");
    #[allow(clippy::cast_precision_loss)]
    let shares: Vec<(Value, f64)> = counts
        .rows
        .into_iter()
        .map(|r| {
            let Value::Int64(n) = r[1] else {
                panic!("count")
            };
            (r[0].clone(), n as f64 * 100.0 / rows as f64)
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
                execute(&view, &forced(q, AccessPath::Column))
            );
        }
        let (index_rows, column_rows) = interleaved(
            9,
            || {
                execute(&view, &forced(&lookup, AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(&lookup, AccessPath::Column)).expect("column");
            },
        );
        let (index_count, column_count) = interleaved(
            9,
            || {
                execute(&view, &forced(&count, AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(&count, AccessPath::Column)).expect("column");
            },
        );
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
        };
        println!(
            "V3 {} ({selectivity:.3}%): lookup index {index_rows:?} / column {column_rows:?} = {:.1}x; count index {index_count:?} / column {column_count:?} = {:.1}x",
            p.category,
            column_rows.as_secs_f64() / index_rows.as_secs_f64(),
            column_count.as_secs_f64() / index_count.as_secs_f64(),
        );
        points.push(p);
    }
    let stat = |f: fn(&nexdb_txn::IndexStats) -> &AtomicUsize| {
        f(engine.index_stats()).load(Ordering::Relaxed)
    };
    println!(
        "V3 index candidates {}, rechecked {} (dirty set), projection fetches {}, store fetches {}",
        stat(|s| &s.candidates),
        stat(|s| &s.rechecked),
        stat(|s| &s.projection_fetches),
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
    assert!(engine.wait_for_coverage(PROJECTION, ts, Duration::from_secs(600)));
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
            execute(&view, &forced(AccessPath::Column))
        );
        let (before_c, before_r) = (stat(|s| &s.candidates), stat(|s| &s.rechecked));
        let (index, column) = interleaved(
            9,
            || {
                execute(&view, &forced(AccessPath::Index)).expect("index");
            },
            || {
                execute(&view, &forced(AccessPath::Column)).expect("column");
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
    /// p50 / p99 / max projection lag.
    pub projection_lag: [Duration; 3],
    /// p50 / p99 / max index lag.
    pub index_lag: [Duration; 3],
    /// Mean lag in the first and last third of the window (projection, index), reported only.
    pub thirds: [[Duration; 2]; 2],
    /// Lag growth over the window from a least-squares fit of lag against time, in seconds
    /// (projection, index).
    pub growth: [f64; 2],
    /// Disconnect resets during the window.
    pub disconnects: usize,
    /// Whether compaction ran every 10 s during the window.
    pub with_compaction: bool,
}

impl V2Result {
    /// Sustained: ≥ 95 % of the target, no disconnect, and lag not growing: the fitted growth
    /// over the window is at most 10 ms for both the projection and the index.
    pub fn sustained(&self) -> bool {
        self.achieved_rows_per_s >= 0.95 * self.target_rows_per_s
            && self.disconnects == 0
            && self.growth.iter().all(|g| *g <= 0.010)
    }
}

/// V2: lag of `complete_through` behind publication at `rate` updated rows/s (100 rows per
/// commit), for `window`, with GC every 100 ms and optionally compaction every 10 s.
pub fn v2(
    engine: &Engine,
    rows: i64,
    rate: f64,
    window: Duration,
    with_compaction: bool,
    seed: u64,
) -> V2Result {
    // Drain the backlog of a previous run, so lag is measured from this window's commits only.
    let drain = Duration::from_secs(600);
    assert!(engine.wait_for_coverage(PROJECTION, engine.visible_ts(), drain));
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
    let samples: Mutex<Vec<(Duration, Duration, Duration)>> = Mutex::new(Vec::new());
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
                    if let Some((rid, old)) = tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read")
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
            let mut last_compact = Instant::now();
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                validator.drain();
                engine.gc();
                if with_compaction && last_compact.elapsed() >= Duration::from_secs(10) {
                    engine.compact(PROJECTION);
                    last_compact = Instant::now();
                }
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
                let pl = lag(engine.projection_coverage(PROJECTION).map(|c| c.upper));
                let il = lag(engine.index_coverage(INDEX).map(|c| c.upper));
                samples
                    .lock()
                    .expect("samples")
                    .push((now - started, pl, il));
            }
        });
    });
    let samples = samples.into_inner().expect("samples");
    let at: Vec<Duration> = samples.iter().map(|s| s.0).collect();
    let p: Vec<Duration> = samples.iter().map(|s| s.1).collect();
    let i: Vec<Duration> = samples.iter().map(|s| s.2).collect();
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
        projection_lag: stats(&p),
        index_lag: stats(&i),
        thirds: [
            [third(&p, false), third(&p, true)],
            [third(&i, false), third(&i, true)],
        ],
        growth: [growth(&at, &p, window), growth(&at, &i, window)],
        disconnects: engine.index_stats().disconnects.load(Ordering::Relaxed)
            + engine.sync_stats().disconnects.load(Ordering::Relaxed) as usize
            - disconnects_before,
        with_compaction,
    };
    println!(
        "V2 target {rate} rows/s{}: achieved {achieved:.0}, projection lag p50/p99/max {:?}, index lag {:?}, thirds {:?}, growth {:?} s, disconnects {}, sustained {}",
        if with_compaction {
            " (+compaction)"
        } else {
            ""
        },
        r.projection_lag,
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
    let executor = ThreadExecutor::new();
    let vfs = Arc::new(SimVfs::new(seed));
    let config = nexdb_txn::EngineConfig {
        lock_stats,
        ..engine_config(Some(executor.clone()))
    };
    let engine = Engine::create(vfs.clone(), config).expect("create");
    setup(&engine, rows, seed);
    (engine, executor, vfs)
}

/// Latency-run results.
#[derive(Debug, Default)]
pub struct Latencies {
    /// Per operation: p50, p95, p99, count.
    pub ops: BTreeMap<&'static str, ([Duration; 3], usize)>,
    /// Per forced-path operation: executions refused with `NotCovered` (not in `ops`).
    pub not_covered: BTreeMap<&'static str, usize>,
    /// Reader snapshot lifetimes p50 / p99.
    pub pins: [Duration; 2],
    /// Projection delta rows: max and p99 of samples.
    pub delta_backlog: [usize; 2],
    /// Row-store versions: max and p99 of samples.
    pub version_backlog: [usize; 2],
    /// WAL bytes / logical bytes, and (WAL + checkpoint + manifest) / logical bytes, with a
    /// checkpoint every 10 s.
    pub write_amplification: [f64; 2],
    /// Segment rows built per second during the run.
    pub compaction_rows_per_s: f64,
    /// Mean duration of a segment build (compaction) during the run.
    pub compaction_mean: Duration,
    /// Committed transactions per second.
    pub commits_per_s: f64,
    /// Per lock class, recorded during the run only (ADR 0019; empty with lock statistics
    /// off).
    pub locks: Vec<LockLine>,
    /// Single-row commit latency (Phase 10 spec): duration of the `commit()` call of
    /// transactions with one mutation, p50 / p99 / p99.9, and the count.
    pub single_row_commit: ([Duration; 3], usize),
    /// Index lag behind `visible_ts` in commits, sampled every 10 ms: p50 / p99 / max while
    /// a projection compaction was in progress, and while none was (F4), with sample counts.
    pub index_lag: [([u64; 3], usize); 2],
    /// Index pumps and prunes that copied the bitmaps / the dirty set because a query held
    /// them (copy-on-write; exempt work, the attribution of long `Index` holds).
    pub index_clones: [usize; 2],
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
    /// Maximum work (rows) per hold since engine start.
    pub max_work: u64,
    /// Maximum exempt work per hold since engine start (Phase 10 spec, "Exempt work").
    pub max_exempt_work: u64,
    /// The hold-time histogram during the run, as (bucket upper bound in µs, holds), non-empty
    /// buckets only.
    pub histogram: Vec<(u64, u64)>,
}

/// The lock statistics accumulated between `before` and `after` (maxima are since start).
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
                max_exempt_work: d.max_exempt_work,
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

/// The latency run: paced writers, readers doing point reads, index lookups and column
/// aggregates (no row-path full scans), GC and compaction in the background.
#[allow(clippy::too_many_lines)]
pub fn latency(
    rows: i64,
    window: Duration,
    commit_rate: f64,
    seed: u64,
    lock_stats: bool,
) -> Latencies {
    let (engine, executor, vfs) = background_engine_with(rows, seed, lock_stats);
    let locks0 = engine.lock_stats();
    let zipf = Zipf::default();
    let wal0 = vfs.appended_bytes("wal-");
    let ckpt0 = vfs.appended_bytes("checkpoint-");
    let manifest0 = vfs.appended_bytes("MANIFEST-");
    let built0 = (
        engine.projection_stats().builds.load(Ordering::Relaxed),
        engine.projection_stats().rows_built.load(Ordering::Relaxed),
        engine
            .projection_stats()
            .build_nanos
            .load(Ordering::Relaxed),
    );
    let done = AtomicBool::new(false);
    let logical = AtomicUsize::new(0);
    let commits = AtomicUsize::new(0);
    let samples: Mutex<BTreeMap<&'static str, Vec<Duration>>> = Mutex::new(BTreeMap::new());
    let not_covered: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());
    let pins: Mutex<Vec<Duration>> = Mutex::new(Vec::new());
    let backlogs: Mutex<(Vec<usize>, Vec<usize>)> = Mutex::new((Vec::new(), Vec::new()));
    // Index lag samples: (during a compaction, without).
    let lags: Mutex<(Vec<u64>, Vec<u64>)> = Mutex::new((Vec::new(), Vec::new()));
    let next_id = std::sync::atomic::AtomicI64::new(rows);
    let started = Instant::now();
    let record = |name: &'static str, d: Duration| {
        samples
            .lock()
            .expect("samples")
            .entry(name)
            .or_default()
            .push(d);
    };
    std::thread::scope(|scope| {
        for w in 0..2u64 {
            let (record, done, logical, commits, zipf, next_id) =
                (&record, &done, &logical, &commits, &zipf, &next_id);
            let engine = &engine;
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed * 10 + w);
                let interval = Duration::from_secs_f64(2.0 / commit_rate);
                let mut intended = Instant::now();
                while !done.load(Ordering::Acquire) {
                    intended += interval;
                    if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    let mut tx = engine.begin();
                    let mut bytes = 0;
                    let kind = rng.random_range(0..10);
                    let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                    if kind < 2 {
                        let row = gen_row(&mut rng, zipf, next_id.fetch_add(1, Ordering::Relaxed));
                        bytes += logical_bytes(Some(&row));
                        tx.insert(ITEMS, row).expect("insert");
                    } else if let Some((rid, old)) =
                        tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read")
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
                    let t = Instant::now();
                    let result = tx.commit();
                    let commit_call = t.elapsed();
                    if let Ok(Some(_)) = result {
                        logical.fetch_add(bytes, Ordering::Relaxed);
                        commits.fetch_add(1, Ordering::Relaxed);
                        record("write txn (from intended start)", intended.elapsed());
                        if single_row {
                            record("single-row commit() call", commit_call);
                        }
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
                        0..=6 => {
                            let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
                            tx.get_by_pk(ITEMS, &Value::Int64(key)).expect("read");
                            record("point read", t.elapsed());
                        }
                        7..=8 => {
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
                            let q = Query::table("items")
                                .group_by(["category"])
                                .agg(sum("value"))
                                .force_access_path(AccessPath::Column);
                            timed("column aggregate scan", t, execute(&tx, &q));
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
            let (mut last_compact, mut last_sample, mut last_versions, mut last_ckpt) =
                (now, now, now, now);
            while started.elapsed() < window {
                std::thread::sleep(Duration::from_millis(10));
                {
                    let compacting = engine.pin_ages().compaction.count > 0;
                    let visible = engine.visible_ts().get();
                    let upper = engine.index_coverage(INDEX).map_or(0, |c| c.upper.get());
                    let mut l = lags.lock().expect("lags");
                    let lag = visible.saturating_sub(upper);
                    if compacting {
                        l.0.push(lag)
                    } else {
                        l.1.push(lag)
                    }
                }
                if last_sample.elapsed() >= Duration::from_millis(100) {
                    validator.drain();
                    engine.gc();
                    let delta = engine.projection_delta_len(PROJECTION).unwrap_or(0);
                    backlogs.lock().expect("backlogs").0.push(delta);
                    last_sample = Instant::now();
                }
                // Counting versions walks the row store under its read lock, which delays
                // commits; sample it once a second and report how long it holds the lock.
                if last_versions.elapsed() >= Duration::from_secs(1) {
                    let t = Instant::now();
                    let versions = engine.version_count(ITEMS);
                    record("version count sample (store read lock)", t.elapsed());
                    backlogs.lock().expect("backlogs").1.push(versions);
                    last_versions = Instant::now();
                }
                if last_compact.elapsed() >= Duration::from_secs(10) {
                    engine.compact(PROJECTION);
                    last_compact = Instant::now();
                }
                if last_ckpt.elapsed() >= Duration::from_secs(10) {
                    let t = Instant::now();
                    engine.checkpoint().expect("checkpoint");
                    record("checkpoint", t.elapsed());
                    last_ckpt = Instant::now();
                }
            }
            done.store(true, Ordering::Release);
        });
    });
    let elapsed = started.elapsed().as_secs_f64();
    let lag_line = |mut v: Vec<u64>| {
        v.sort_unstable();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let at = |q: f64| {
            v.get(((v.len().max(1) - 1) as f64 * q) as usize)
                .copied()
                .unwrap_or(0)
        };
        ([at(0.5), at(0.99), v.last().copied().unwrap_or(0)], v.len())
    };
    let (during, without) = lags.into_inner().expect("lags");
    let index_lag = [lag_line(during), lag_line(without)];
    let mut out = Latencies {
        not_covered: not_covered.into_inner().expect("not covered"),
        index_lag,
        ..Latencies::default()
    };
    for (name, v) in samples.into_inner().expect("samples") {
        if name == "single-row commit() call" {
            out.single_row_commit = (
                [
                    percentile(&v, 50.0),
                    percentile(&v, 99.0),
                    percentile(&v, 99.9),
                ],
                v.len(),
            );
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
    let (delta, versions) = backlogs.into_inner().expect("backlogs");
    let max_p99 = |v: &[usize]| {
        let mut s = v.to_vec();
        s.sort_unstable();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let p99 = s
            .get(((s.len().max(1) - 1) as f64 * 0.99) as usize)
            .copied()
            .unwrap_or(0);
        [s.last().copied().unwrap_or(0), p99]
    };
    out.delta_backlog = max_p99(&delta);
    out.version_backlog = max_p99(&versions);
    #[allow(clippy::cast_precision_loss)]
    {
        let logical = logical.load(Ordering::Relaxed).max(1) as f64;
        let wal = (vfs.appended_bytes("wal-") - wal0) as f64;
        let ckpt = (vfs.appended_bytes("checkpoint-") - ckpt0) as f64;
        let manifest = (vfs.appended_bytes("MANIFEST-") - manifest0) as f64;
        out.write_amplification = [wal / logical, (wal + ckpt + manifest) / logical];
        let stats = engine.projection_stats();
        let builds = stats.builds.load(Ordering::Relaxed) - built0.0;
        let rows_built = stats.rows_built.load(Ordering::Relaxed) - built0.1;
        let nanos = stats.build_nanos.load(Ordering::Relaxed) - built0.2;
        out.compaction_rows_per_s = rows_built as f64 / (nanos.max(1) as f64 / 1e9);
        out.compaction_mean =
            Duration::from_nanos(nanos / u64::try_from(builds.max(1)).expect("fits"));
        out.commits_per_s = commits.load(Ordering::Relaxed) as f64 / elapsed;
    }
    out.locks = lock_lines(&locks0, engine.lock_stats());
    out.index_clones = [
        engine.index_stats().bitmap_clones.load(Ordering::Relaxed),
        engine.index_stats().dirty_clones.load(Ordering::Relaxed),
    ];
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    println!("latency run: {out:#?}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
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
            projection_lag: [Duration::ZERO; 3],
            index_lag: [Duration::ZERO; 3],
            thirds: [[Duration::ZERO; 2]; 2],
            growth: [0.0, 0.0],
            disconnects: 0,
            with_compaction: false,
        };
        assert!(r.sustained());
        r.growth[1] = g;
        assert!(!r.sustained(), "a backlog rising 40 ms is not sustained");
        r.growth[1] = 0.0;
        r.achieved_rows_per_s = 9_000.0;
        assert!(!r.sustained());
    }
}
