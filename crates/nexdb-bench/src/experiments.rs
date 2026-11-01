//! The measurement runs (Phase 7 spec, "Runs", "Measurements", "Value hypotheses"). Each
//! function prints its numbers and returns them; thresholds are applied by the caller.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query, col, count_star, lit, sum};
use nexdb_core::{DataType, Timestamp, Value};
use nexdb_log::SimVfs;
use nexdb_query::execute;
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
pub fn v1(rows: i64, seed: u64) -> (Vec<V1Point>, Duration) {
    let engine = Engine::create(Arc::new(SimVfs::new(seed)), engine_config(None)).expect("create");
    setup(&engine, rows, seed);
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
        assert!(engine.wait_for_coverage(
            PROJECTION,
            engine.visible_ts(),
            Duration::from_secs(600)
        ));
        engine.gc();
        let delta_rows = engine.projection_delta_len(PROJECTION).expect("projection");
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
    // Reported only: segment decode + aggregate directly on the column API.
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
    println!(
        "V1 micro: segment decode + group sum over {} rows: {micro:?} ({} groups)",
        segment.len(),
        sums.len()
    );
    (points, micro)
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
    setup(&engine, rows, seed);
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
    points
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
    /// Mean lag in the first and last third of the window (projection, index), for growth.
    pub thirds: [[Duration; 2]; 2],
    /// Disconnect resets during the window.
    pub disconnects: usize,
    /// Whether compaction ran every 10 s during the window.
    pub with_compaction: bool,
}

impl V2Result {
    /// Sustained: ≥ 95 % of the target, no disconnect, lag not growing (last third at most
    /// twice the first third plus 10 ms).
    pub fn sustained(&self) -> bool {
        let grows = |t: [Duration; 2]| t[1] > t[0] * 2 + Duration::from_millis(10);
        self.achieved_rows_per_s >= 0.95 * self.target_rows_per_s
            && self.disconnects == 0
            && !grows(self.thirds[0])
            && !grows(self.thirds[1])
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
    let published: Mutex<VecDeque<(Timestamp, Instant)>> = Mutex::new(VecDeque::new());
    let done = AtomicBool::new(false);
    let committed_rows = AtomicUsize::new(0);
    let disconnects_before = engine.index_stats().disconnects.load(Ordering::Relaxed)
        + engine.projection_stats().resets.load(Ordering::Relaxed);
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
                samples.lock().expect("samples").push((pl, il));
            }
        });
    });
    let samples = samples.into_inner().expect("samples");
    let (p, i): (Vec<Duration>, Vec<Duration>) = samples.iter().copied().unzip();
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
        disconnects: engine.index_stats().disconnects.load(Ordering::Relaxed)
            + engine.projection_stats().resets.load(Ordering::Relaxed)
            - disconnects_before,
        with_compaction,
    };
    println!(
        "V2 target {rate} rows/s{}: achieved {achieved:.0}, projection lag p50/p99/max {:?}, index lag {:?}, thirds {:?}, disconnects {}, sustained {}",
        if with_compaction {
            " (+compaction)"
        } else {
            ""
        },
        r.projection_lag,
        r.index_lag,
        r.thirds,
        r.disconnects,
        r.sustained()
    );
    r
}

/// A loaded 1M-row engine with a maintenance thread, for V2 and the latency run.
pub fn background_engine(rows: i64, seed: u64) -> (Engine, Arc<ThreadExecutor>, Arc<SimVfs>) {
    let executor = ThreadExecutor::new();
    let vfs = Arc::new(SimVfs::new(seed));
    let engine =
        Engine::create(vfs.clone(), engine_config(Some(executor.clone()))).expect("create");
    setup(&engine, rows, seed);
    (engine, executor, vfs)
}

/// Latency-run results.
#[derive(Debug, Default)]
pub struct Latencies {
    /// Per operation: p50, p95, p99, count.
    pub ops: BTreeMap<&'static str, ([Duration; 3], usize)>,
    /// Reader snapshot lifetimes p50 / p99.
    pub pins: [Duration; 2],
    /// Projection delta rows: max and p99 of samples.
    pub delta_backlog: [usize; 2],
    /// Row-store versions: max and p99 of samples.
    pub version_backlog: [usize; 2],
    /// WAL bytes / logical bytes, and (WAL + checkpoint) / logical bytes.
    pub write_amplification: [f64; 2],
    /// Segment rows built per second during the run.
    pub compaction_rows_per_s: f64,
    /// Committed transactions per second.
    pub commits_per_s: f64,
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
pub fn latency(rows: i64, window: Duration, commit_rate: f64, seed: u64) -> Latencies {
    let (engine, executor, vfs) = background_engine(rows, seed);
    let zipf = Zipf::default();
    let wal0 = vfs.appended_bytes("wal-");
    let ckpt0 = vfs.appended_bytes("checkpoint-");
    let built0 = (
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
    let pins: Mutex<Vec<Duration>> = Mutex::new(Vec::new());
    let backlogs: Mutex<(Vec<usize>, Vec<usize>)> = Mutex::new((Vec::new(), Vec::new()));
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
                    if let Ok(Some(_)) = tx.commit() {
                        logical.fetch_add(bytes, Ordering::Relaxed);
                        commits.fetch_add(1, Ordering::Relaxed);
                        record("write txn (from intended start)", intended.elapsed());
                    }
                }
            });
        }
        for r in 0..2u64 {
            let (record, done, zipf, pins, next_id) = (&record, &done, &zipf, &pins, &next_id);
            let engine = &engine;
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed * 10 + 5 + r);
                while !done.load(Ordering::Acquire) {
                    let pinned = Instant::now();
                    let tx = engine.begin();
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
                            if execute(&tx, &q.force_access_path(AccessPath::Index)).is_ok() {
                                record("index facet count (Zipf category)", t.elapsed());
                            }
                        }
                        _ => {
                            let q = Query::table("items")
                                .group_by(["category"])
                                .agg(sum("value"))
                                .force_access_path(AccessPath::Column);
                            if execute(&tx, &q).is_ok() {
                                record("column aggregate scan", t.elapsed());
                            }
                        }
                    }
                    drop(tx);
                    pins.lock().expect("pins").push(pinned.elapsed());
                }
            });
        }
        scope.spawn(|| {
            let (mut last_compact, mut last_sample) = (Instant::now(), Instant::now());
            while started.elapsed() < window {
                std::thread::sleep(Duration::from_millis(10));
                if last_sample.elapsed() >= Duration::from_millis(100) {
                    engine.gc();
                    let mut b = backlogs.lock().expect("backlogs");
                    b.0.push(engine.projection_delta_len(PROJECTION).unwrap_or(0));
                    b.1.push(engine.version_count(ITEMS));
                    last_sample = Instant::now();
                }
                if last_compact.elapsed() >= Duration::from_secs(10) {
                    engine.compact(PROJECTION);
                    last_compact = Instant::now();
                }
            }
            done.store(true, Ordering::Release);
        });
    });
    let elapsed = started.elapsed().as_secs_f64();
    engine.checkpoint().expect("checkpoint");
    let mut out = Latencies::default();
    for (name, v) in samples.into_inner().expect("samples") {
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
        out.write_amplification = [wal / logical, (wal + ckpt) / logical];
        let rows_built = engine.projection_stats().rows_built.load(Ordering::Relaxed) - built0.0;
        let nanos = engine
            .projection_stats()
            .build_nanos
            .load(Ordering::Relaxed)
            - built0.1;
        out.compaction_rows_per_s = rows_built as f64 / (nanos.max(1) as f64 / 1e9);
        out.commits_per_s = commits.load(Ordering::Relaxed) as f64 / elapsed;
    }
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    println!("latency run: {out:#?}");
    out
}
