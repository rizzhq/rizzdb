//! Standing comparison table protocol helpers and RizzDB runners (`docs/records/experiments/comparison-table.md`).
//!
//! Provides the deterministic workload generator, exact nearest-rank percentile computation,
//! directory size accounting, process CPU time sampling, and the RizzDB OLTP (4-thread and
//! 1-thread) and 10M-row analytics runners shared with the multi-engine `standing-driver` binary.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use rand::Rng as _;
use rand::RngExt as _;
use rand::SeedableRng as _;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
use rizzdb_log::StdVfs;
use rizzdb_txn::{Durability, Engine, EngineConfig, Maintenance, RowStorage};

use crate::eshop::{
    Zipf, analytics_from_day, analytics_line, analytics_row, lines_def, peak_rss_kib, result_csv,
    single_query,
};
use crate::experiments::SETTLE;

/// Memory budget specified by the standing comparison table protocol (4 GiB).
pub const STANDING_BUDGET_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Initial row count for the `accounts` OLTP and embedded workloads (1,000,000).
pub const STANDING_INITIAL_ROWS: i64 = 1_000_000;
/// Bulk-load transaction size for `accounts` (1,000 rows).
pub const STANDING_LOAD_BATCH: i64 = 1_000;
/// Number of timed query rounds in the standing analytics protocol (discard 1st, median of 5).
pub const STANDING_ANALYTICS_ROUNDS: usize = 6;

const PHASE_WARMUP: u8 = 0;
const PHASE_MEASURE: u8 = 1;
const PHASE_STOP: u8 = 2;

/// Formats `accounts.filler`: decimal `id`, left-padded with `'x'` to 100 characters.
#[must_use]
pub fn format_filler(id: i64) -> String {
    format!("{id:x>100}")
}

/// One transaction drawn by [`StandingRng`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandingOp {
    /// Point read of `accounts.balance` by primary key.
    Read(i64),
    /// Read-modify-write incrementing `accounts.balance` by 1.
    Update(i64),
    /// Insert a fresh account row with `balance = 0` and [`format_filler`].
    Insert(i64),
}

/// Deterministic per-thread ChaCha8 workload generator matching `comparison-table.md`.
pub struct StandingRng {
    rng: ChaCha8Rng,
    thread: u64,
    initial_rows: i64,
    inserts: u64,
}

impl StandingRng {
    /// Creates a generator seeded with `seed * 1000 + thread`.
    #[must_use]
    pub fn new(seed: u64, thread: u64, initial_rows: i64) -> Self {
        Self {
            rng: ChaCha8Rng::seed_from_u64(seed.saturating_mul(1_000).saturating_add(thread)),
            thread,
            initial_rows,
            inserts: 0,
        }
    }

    /// Draws the next operation: `<50` read, `<90` update, else insert (`initial_rows + thread + 4*n`).
    pub fn next_op(&mut self) -> StandingOp {
        let op = self.rng.next_u32() % 100;
        if op < 50 {
            let id = self.rng.random_range(0..self.initial_rows);
            StandingOp::Read(id)
        } else if op < 90 {
            let id = self.rng.random_range(0..self.initial_rows);
            StandingOp::Update(id)
        } else {
            let n = self.inserts;
            self.inserts += 1;
            let offset = i64::try_from(self.thread + 4 * n).unwrap_or(i64::MAX);
            StandingOp::Insert(self.initial_rows.saturating_add(offset))
        }
    }
}

/// Exact nearest-rank percentile over a sorted non-empty slice of nanosecond latencies.
///
/// `pct_milli` is the percentile multiplied by 1,000 (e.g. `50_000` for p50, `99_000` for p99,
/// `99_900` for p99.9).
#[must_use]
pub fn nearest_rank_percentile_ns(sorted: &[u64], pct_milli: u64) -> u64 {
    let n = sorted.len();
    if n == 0 {
        return 0;
    }
    let n_u128 = u128::try_from(n).unwrap_or(1);
    let rank = (u128::from(pct_milli) * n_u128).div_ceil(100_000);
    let idx = usize::try_from(rank.saturating_sub(1))
        .unwrap_or(n - 1)
        .min(n - 1);
    sorted[idx]
}

/// Exact nearest-rank latency percentiles in microseconds.
#[derive(Clone, Copy, Debug, Default)]
pub struct LatencySummary {
    /// Sample count.
    pub count: usize,
    /// Exact nearest-rank p50 latency in microseconds.
    pub p50_us: f64,
    /// Exact nearest-rank p99 latency in microseconds.
    pub p99_us: f64,
    /// Exact nearest-rank p99.9 latency in microseconds.
    pub p999_us: f64,
}

impl LatencySummary {
    /// Sorts `lats_ns` in place and computes exact nearest-rank p50, p99, and p99.9.
    #[allow(clippy::cast_precision_loss)]
    pub fn from_nanos(lats_ns: &mut [u64]) -> Self {
        lats_ns.sort_unstable();
        Self {
            count: lats_ns.len(),
            p50_us: nearest_rank_percentile_ns(lats_ns, 50_000) as f64 / 1_000.0,
            p99_us: nearest_rank_percentile_ns(lats_ns, 99_000) as f64 / 1_000.0,
            p999_us: nearest_rank_percentile_ns(lats_ns, 99_900) as f64 / 1_000.0,
        }
    }

    /// Encodes this summary as JSON.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "count": self.count,
            "p50_us": self.p50_us,
            "p99_us": self.p99_us,
            "p999_us": self.p999_us,
        })
    }
}

/// Process CPU time snapshot sampled from `/proc/self/stat` (user + system seconds).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcCpu {
    /// User-mode CPU seconds since process start.
    pub user_secs: f64,
    /// Kernel-mode CPU seconds since process start.
    pub sys_secs: f64,
}

impl ProcCpu {
    /// Reads current process user and system CPU time from `/proc/self/stat`.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn sample() -> Self {
        let Ok(raw) = std::fs::read_to_string("/proc/self/stat") else {
            return Self::default();
        };
        let Some(rparen) = raw.rfind(')') else {
            return Self::default();
        };
        // Fields after `)` start at field 3 (state); utime is field 14 (index 11), stime is 15 (index 12).
        let fields: Vec<&str> = raw[rparen + 1..].split_whitespace().collect();
        let utime: u64 = fields.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
        let stime: u64 = fields.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
        // Linux USER_HZ is 100 ticks/sec across x86_64/aarch64.
        Self {
            user_secs: utime as f64 / 100.0,
            sys_secs: stime as f64 / 100.0,
        }
    }

    /// Computes delta CPU time between `end` and `start`.
    #[must_use]
    pub fn delta(start: Self, end: Self) -> Self {
        Self {
            user_secs: (end.user_secs - start.user_secs).max(0.0),
            sys_secs: (end.sys_secs - start.sys_secs).max(0.0),
        }
    }
}

/// Recursively computes apparent file sizes under `dir`: `(total_bytes, non_wal_bytes)`.
///
/// Matches `du -sb` apparent file bytes (excluding directory metadata blocks) and excludes any
/// path component where `is_wal` returns `true`.
#[must_use]
pub fn dir_sizes_excluding(dir: &Path, is_wal: &impl Fn(&str) -> bool) -> (u64, u64) {
    fn walk(path: &Path, in_wal: bool, is_wal: &impl Fn(&str) -> bool) -> (u64, u64) {
        let Ok(rd) = std::fs::read_dir(path) else {
            return (0, 0);
        };
        let mut total = 0u64;
        let mut non_wal = 0u64;
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let entry_wal = in_wal || is_wal(&name_s);
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                let (t, nw) = walk(&entry.path(), entry_wal, is_wal);
                total += t;
                non_wal += nw;
            } else if meta.is_file() {
                let len = meta.len();
                total += len;
                if !entry_wal {
                    non_wal += len;
                }
            }
        }
        (total, non_wal)
    }
    walk(dir, false, is_wal)
}

/// Predicate identifying RizzDB WAL segment files.
#[must_use]
pub fn is_rizzdb_wal_name(name: &str) -> bool {
    name.starts_with("wal.") || name.ends_with(".wal")
}

/// Options for a standing OLTP or embedded comparison run.
#[derive(Clone, Debug)]
pub struct StandingOltpOpts {
    /// Empty directory for the run's database files.
    pub dir: PathBuf,
    /// Initial number of `accounts` rows (1,000,000 in the standing protocol).
    pub rows: i64,
    /// Client worker threads (`4` for PostgreSQL comparison, `1` for SQLite comparison).
    pub threads: usize,
    /// Run seed (`1`, `2`, or `3`).
    pub seed: u64,
    /// Warm-up duration in seconds (`30` in the standing protocol).
    pub warmup_secs: u64,
    /// Initial measured window duration in seconds (`120` in the standing protocol).
    pub window_secs: u64,
    /// Extension step in seconds when waiting for a flush (`120` in the standing protocol).
    pub step_secs: u64,
    /// Maximum measured window in seconds (`600` in the standing protocol).
    pub max_window_secs: u64,
    /// Whether to apply the flush-extension window rule (`true` for RizzDB).
    pub extend_until_flush: bool,
    /// LSM memory budget in bytes (`4 GiB` in the standing protocol).
    pub budget_bytes: u64,
}

impl Default for StandingOltpOpts {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("standing-oltp"),
            rows: STANDING_INITIAL_ROWS,
            threads: 4,
            seed: 1,
            warmup_secs: 30,
            window_secs: 120,
            step_secs: 120,
            max_window_secs: 600,
            extend_until_flush: true,
            budget_bytes: STANDING_BUDGET_BYTES,
        }
    }
}

/// Per-operation latency breakdown.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpLatencies {
    /// Read transactions.
    pub read: LatencySummary,
    /// Update transactions.
    pub update: LatencySummary,
    /// Insert transactions.
    pub insert: LatencySummary,
}

impl OpLatencies {
    /// Encodes the per-operation latency breakdown as JSON.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "read": self.read.to_json(),
            "update": self.update.to_json(),
            "insert": self.insert.to_json(),
        })
    }
}

/// Structured report for one standing OLTP/embedded run across any system.
#[derive(Clone, Debug)]
pub struct StandingOltpReport {
    /// Engine name (`"rizzdb"`, `"postgres"`, `"sqlite"`).
    pub system: String,
    /// Engine version / build header.
    pub version: String,
    /// Number of client threads.
    pub threads: usize,
    /// Run seed.
    pub seed: u64,
    /// Initial loaded rows.
    pub rows: i64,
    /// Bulk load elapsed seconds.
    pub load_secs: f64,
    /// Post-load settle / checkpoint / vacuum elapsed seconds.
    pub settle_secs: f64,
    /// Warm-up duration in seconds.
    pub warmup_secs: f64,
    /// Actual measured window duration in seconds.
    pub window_secs: f64,
    /// Target window seconds (120..=600) used to drive the competitor run.
    pub window_target_secs: u64,
    /// True if RizzDB reached `max_window_secs` without completing a flush in the window.
    pub no_flush_in_window: bool,
    /// Total transactions completed during the measured window.
    pub tx_total: u64,
    /// Throughput (`tx_total / window_secs`).
    pub tx_per_sec: f64,
    /// Write-conflict retries (RizzDB only; 0 for PG/SQLite).
    pub write_conflicts: u64,
    /// Pooled latency percentiles over all measured transactions.
    pub pooled: LatencySummary,
    /// Per-operation latency percentiles.
    pub by_op: OpLatencies,
    /// Table flushes completed during the window.
    pub flushes: u64,
    /// Table compactions installed during the window.
    pub compactions: u64,
    /// Checkpoints completed during the window.
    pub checkpoints: u64,
    /// GC passes completed during the window.
    pub gc_passes: u64,
    /// WAL bytes appended during the window.
    pub wal_window_bytes: u64,
    /// WAL bytes retained at window end.
    pub wal_retained_bytes: u64,
    /// Total data directory bytes before close/settle.
    pub dir_bytes: u64,
    /// Non-WAL data directory bytes before close/settle.
    pub dir_non_wal_bytes: u64,
    /// Process CPU time over the full run (`user + sys`).
    pub cpu_total: ProcCpu,
    /// Process CPU time over the measured window (`user + sys`).
    pub cpu_window: ProcCpu,
    /// Peak RSS in KiB.
    pub peak_rss_kib: u64,
    /// Background worker threads configured (if applicable).
    pub worker_threads: usize,
    /// Whether `testing` feature was compiled into `rizzdb-txn`.
    pub built_with_testing: bool,
    /// Non-default settings recorded for reproducibility.
    pub settings: String,
    /// Anti-optimization accumulator.
    pub sink: i64,
}

impl StandingOltpReport {
    /// Serializes the report to a JSON value.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "system": self.system,
            "version": self.version,
            "threads": self.threads,
            "seed": self.seed,
            "rows": self.rows,
            "load_secs": self.load_secs,
            "settle_secs": self.settle_secs,
            "warmup_secs": self.warmup_secs,
            "window_secs": self.window_secs,
            "window_target_secs": self.window_target_secs,
            "no_flush_in_window": self.no_flush_in_window,
            "tx_total": self.tx_total,
            "tx_per_sec": self.tx_per_sec,
            "write_conflicts": self.write_conflicts,
            "pooled": self.pooled.to_json(),
            "by_op": self.by_op.to_json(),
            "flushes": self.flushes,
            "compactions": self.compactions,
            "checkpoints": self.checkpoints,
            "gc_passes": self.gc_passes,
            "wal_window_bytes": self.wal_window_bytes,
            "wal_retained_bytes": self.wal_retained_bytes,
            "dir_bytes": self.dir_bytes,
            "dir_non_wal_bytes": self.dir_non_wal_bytes,
            "cpu_total_user_secs": self.cpu_total.user_secs,
            "cpu_total_sys_secs": self.cpu_total.sys_secs,
            "cpu_window_user_secs": self.cpu_window.user_secs,
            "cpu_window_sys_secs": self.cpu_window.sys_secs,
            "peak_rss_kib": self.peak_rss_kib,
            "worker_threads": self.worker_threads,
            "built_with_testing": self.built_with_testing,
            "settings": self.settings,
            "sink": self.sink,
        })
    }

    /// Renders a concise human-readable summary.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn render(&self) -> String {
        let mut out = String::new();
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "=== Standing OLTP: {} (threads={}, seed={}, rows={}) ===",
            self.system, self.threads, self.seed, self.rows
        );
        let _ = writeln!(
            out,
            "version: {} | testing={} | workers={} | settings: {}",
            self.version, self.built_with_testing, self.worker_threads, self.settings
        );
        let _ = writeln!(
            out,
            "load: {:.2} s | settle: {:.2} s | warmup: {:.2} s | window: {:.2} s (target={} s{})",
            self.load_secs,
            self.settle_secs,
            self.warmup_secs,
            self.window_secs,
            self.window_target_secs,
            if self.no_flush_in_window {
                ", no flush in window"
            } else {
                ""
            }
        );
        let _ = writeln!(
            out,
            "throughput: {:.1} tx/s ({} tx, {} write_conflicts)",
            self.tx_per_sec, self.tx_total, self.write_conflicts
        );
        let _ = writeln!(
            out,
            "pooled latency (us): p50={:.1} p99={:.1} p99.9={:.1}",
            self.pooled.p50_us, self.pooled.p99_us, self.pooled.p999_us
        );
        let _ = writeln!(
            out,
            "per-op latency (us): read p50={:.1}/p99={:.1}/p99.9={:.1} (n={}) | update p50={:.1}/p99={:.1}/p99.9={:.1} (n={}) | insert p50={:.1}/p99={:.1}/p99.9={:.1} (n={})",
            self.by_op.read.p50_us,
            self.by_op.read.p99_us,
            self.by_op.read.p999_us,
            self.by_op.read.count,
            self.by_op.update.p50_us,
            self.by_op.update.p99_us,
            self.by_op.update.p999_us,
            self.by_op.update.count,
            self.by_op.insert.p50_us,
            self.by_op.insert.p99_us,
            self.by_op.insert.p999_us,
            self.by_op.insert.count,
        );
        let _ = writeln!(
            out,
            "maintenance in window: flushes={} compactions={} checkpoints={} gc_passes={} wal_window={} B wal_retained={} B",
            self.flushes,
            self.compactions,
            self.checkpoints,
            self.gc_passes,
            self.wal_window_bytes,
            self.wal_retained_bytes
        );
        let _ = writeln!(
            out,
            "size: total={} B ({:.2} MiB) | non-WAL={} B ({:.2} MiB)",
            self.dir_bytes,
            self.dir_bytes as f64 / (1024.0 * 1024.0),
            self.dir_non_wal_bytes,
            self.dir_non_wal_bytes as f64 / (1024.0 * 1024.0)
        );
        let _ = writeln!(
            out,
            "cpu: total user={:.2}s sys={:.2}s | window user={:.2}s sys={:.2}s | peak_rss={} MiB | sink={}",
            self.cpu_total.user_secs,
            self.cpu_total.sys_secs,
            self.cpu_window.user_secs,
            self.cpu_window.sys_secs,
            self.peak_rss_kib >> 10,
            self.sink
        );
        out
    }
}

/// Runs the RizzDB side of Sections 1 and 2 of the standing comparison table.
///
/// # Panics
///
/// Panics if `opts.dir` cannot be created or an unexpected engine error occurs.
#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
pub fn run_rizzdb_oltp(opts: &StandingOltpOpts) -> StandingOltpReport {
    let cpu_run_start = ProcCpu::sample();
    std::fs::create_dir_all(&opts.dir).expect("create standing dir");
    let vfs = Arc::new(StdVfs::new(&opts.dir).expect("StdVfs"));
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        ..EngineConfig::default()
    };
    cfg.lsm.memory_budget = opts.budget_bytes;
    let worker_threads = match cfg.maintenance {
        Maintenance::Background { workers } => workers,
        Maintenance::Manual | Maintenance::Executor(_) => 0,
    };
    let engine = Arc::new(Engine::create(vfs, cfg).expect("Engine::create"));

    let (tid, _) = engine
        .create_table(TableDefInput {
            name: "accounts".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "balance".into(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "filler".into(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create accounts");

    // 1. Bulk load in 1,000-row durable transactions.
    let t_load = Instant::now();
    let load_sess = engine.session();
    let mut id = 0i64;
    while id < opts.rows {
        let end = (id + STANDING_LOAD_BATCH).min(opts.rows);
        let mut tx = load_sess.begin().expect("begin load");
        tx.set_durability(Durability::Sync);
        for cur in id..end {
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(cur),
                    Value::Int64(0),
                    Value::text(&format_filler(cur)),
                ]),
            )
            .expect("insert load");
        }
        tx.commit().expect("commit load");
        id = end;
    }
    let load_secs = t_load.elapsed().as_secs_f64();

    // 2. Settle without forced full compaction.
    let t_settle = Instant::now();
    engine.checkpoint_flushing().expect("checkpoint_flushing");
    engine.gc();
    engine.settle(SETTLE).expect("settle");
    engine.checkpoint().expect("checkpoint");
    let settle_secs = t_settle.elapsed().as_secs_f64();

    // 3. Closed-loop worker threads (warm-up + measured window with flush extension rule).
    let phase = Arc::new(AtomicU8::new(PHASE_WARMUP));
    let start_barrier = Arc::new(Barrier::new(opts.threads + 1));
    let conflicts = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(opts.threads);
    for t in 0..opts.threads {
        let engine = Arc::clone(&engine);
        let phase = Arc::clone(&phase);
        let barrier = Arc::clone(&start_barrier);
        let conflicts = Arc::clone(&conflicts);
        let seed = opts.seed;
        let rows = opts.rows;
        handles.push(std::thread::spawn(move || {
            let sess = engine.session();
            let mut rng = StandingRng::new(seed, u64::try_from(t).unwrap_or(0), rows);
            let mut read_lats = Vec::with_capacity(65_536);
            let mut update_lats = Vec::with_capacity(65_536);
            let mut insert_lats = Vec::with_capacity(16_384);
            let mut sink = 0i64;

            barrier.wait();
            loop {
                let cur_phase = phase.load(Ordering::Acquire);
                if cur_phase == PHASE_STOP {
                    break;
                }
                let op = rng.next_op();
                let t0 = Instant::now();
                let mut local_conflicts = 0u64;
                match op {
                    StandingOp::Read(key_id) => {
                        let tx = sess.begin().expect("begin read");
                        let (_, row) = tx
                            .get_by_pk(tid, &[Value::Int64(key_id)])
                            .expect("get_by_pk")
                            .expect("account exists");
                        if let Value::Int64(b) = row.values()[1] {
                            sink = sink.wrapping_add(b);
                        }
                    }
                    StandingOp::Update(key_id) => loop {
                        let mut tx = sess.begin().expect("begin update");
                        tx.set_durability(Durability::Sync);
                        let (rid, row) = tx
                            .get_by_pk(tid, &[Value::Int64(key_id)])
                            .expect("get_by_pk update")
                            .expect("account exists");
                        let mut vals = row.values().to_vec();
                        if let Value::Int64(ref mut b) = vals[1] {
                            *b += 1;
                            sink = sink.wrapping_add(*b);
                        }
                        if let Err(err) = tx.update(tid, rid, Row::new(vals)) {
                            if matches!(err, Error::WriteConflict { .. } | Error::DeadlockDetected)
                            {
                                local_conflicts += 1;
                                continue;
                            }
                            panic!("unexpected update error: {err}");
                        }
                        match tx.commit() {
                            Ok(_) => break,
                            Err(Error::WriteConflict { .. }) => {
                                local_conflicts += 1;
                            }
                            Err(err) => panic!("unexpected commit error: {err}"),
                        }
                    },
                    StandingOp::Insert(new_id) => {
                        let filler = format_filler(new_id);
                        loop {
                            let mut tx = sess.begin().expect("begin insert");
                            tx.set_durability(Durability::Sync);
                            tx.insert(
                                tid,
                                Row::new(vec![
                                    Value::Int64(new_id),
                                    Value::Int64(0),
                                    Value::text(&filler),
                                ]),
                            )
                            .expect("insert");
                            match tx.commit() {
                                Ok(_) => break,
                                Err(Error::WriteConflict { .. }) => {
                                    local_conflicts += 1;
                                }
                                Err(err) => panic!("unexpected insert commit error: {err}"),
                            }
                        }
                    }
                }
                let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let end_phase = phase.load(Ordering::Acquire);
                if cur_phase == PHASE_MEASURE && end_phase == PHASE_MEASURE {
                    if local_conflicts > 0 {
                        conflicts.fetch_add(local_conflicts, Ordering::Relaxed);
                    }
                    match op {
                        StandingOp::Read(_) => read_lats.push(elapsed_ns),
                        StandingOp::Update(_) => update_lats.push(elapsed_ns),
                        StandingOp::Insert(_) => insert_lats.push(elapsed_ns),
                    }
                }
            }
            (read_lats, update_lats, insert_lats, sink)
        }));
    }

    start_barrier.wait();
    let t_warm = Instant::now();
    if opts.warmup_secs > 0 {
        std::thread::sleep(Duration::from_secs(opts.warmup_secs));
    }
    let warmup_secs = t_warm.elapsed().as_secs_f64();

    // Begin measured window.
    let status_start = engine.lsm_status(tid).unwrap_or_default();
    let metrics_start = engine.metrics();
    let cpu_win_start = ProcCpu::sample();
    let t_win = Instant::now();
    phase.store(PHASE_MEASURE, Ordering::Release);

    let mut target_secs = opts.window_secs;
    if opts.window_secs > 0 {
        std::thread::sleep(Duration::from_secs(opts.window_secs));
    }
    while opts.extend_until_flush
        && target_secs < opts.max_window_secs
        && engine.lsm_status(tid).unwrap_or_default().flushes == status_start.flushes
    {
        let step = opts.step_secs.min(opts.max_window_secs - target_secs);
        if step == 0 {
            break;
        }
        std::thread::sleep(Duration::from_secs(step));
        target_secs += step;
    }

    phase.store(PHASE_STOP, Ordering::Release);
    let window_secs = t_win.elapsed().as_secs_f64().max(1e-9);
    let cpu_win_end = ProcCpu::sample();
    let status_end = engine.lsm_status(tid).unwrap_or_default();
    let metrics_end = engine.metrics();

    let mut all_reads = Vec::new();
    let mut all_updates = Vec::new();
    let mut all_inserts = Vec::new();
    let mut sink = 0i64;
    for h in handles {
        let (r, u, i, s) = h.join().expect("worker join");
        all_reads.extend_from_slice(&r);
        all_updates.extend_from_slice(&u);
        all_inserts.extend_from_slice(&i);
        sink = sink.wrapping_add(s);
    }

    let mut pooled_lats =
        Vec::with_capacity(all_reads.len() + all_updates.len() + all_inserts.len());
    pooled_lats.extend_from_slice(&all_reads);
    pooled_lats.extend_from_slice(&all_updates);
    pooled_lats.extend_from_slice(&all_inserts);

    let pooled = LatencySummary::from_nanos(&mut pooled_lats);
    let by_op = OpLatencies {
        read: LatencySummary::from_nanos(&mut all_reads),
        update: LatencySummary::from_nanos(&mut all_updates),
        insert: LatencySummary::from_nanos(&mut all_inserts),
    };
    let tx_total = u64::try_from(pooled.count).unwrap_or(0);
    let flushes = status_end.flushes.saturating_sub(status_start.flushes);
    let compactions = status_end
        .compactions
        .saturating_sub(status_start.compactions);
    let checkpoints = (metrics_end.lsm.task_checkpoints + metrics_end.lsm.help_checkpoints)
        .saturating_sub(metrics_start.lsm.task_checkpoints + metrics_start.lsm.help_checkpoints);
    let gc_passes = metrics_end
        .retention
        .gc_passes
        .saturating_sub(metrics_start.retention.gc_passes);
    let wal_window_bytes = metrics_end
        .wal_appended_bytes
        .saturating_sub(metrics_start.wal_appended_bytes);
    let wal_retained_bytes = metrics_end.wal_retained_bytes;

    // Measure on-disk directory sizes before any further settling/closing.
    let (dir_bytes, dir_non_wal_bytes) = dir_sizes_excluding(&opts.dir, &is_rizzdb_wal_name);

    let engine = Arc::try_unwrap(engine).expect("sole engine owner");
    engine.close().expect("engine close");
    let cpu_run_end = ProcCpu::sample();

    StandingOltpReport {
        system: "rizzdb".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        threads: opts.threads,
        seed: opts.seed,
        rows: opts.rows,
        load_secs,
        settle_secs,
        warmup_secs,
        window_secs,
        window_target_secs: target_secs,
        no_flush_in_window: opts.extend_until_flush && flushes == 0,
        tx_total,
        tx_per_sec: tx_total as f64 / window_secs,
        write_conflicts: conflicts.load(Ordering::Relaxed),
        pooled,
        by_op,
        flushes,
        compactions,
        checkpoints,
        gc_passes,
        wal_window_bytes,
        wal_retained_bytes,
        dir_bytes,
        dir_non_wal_bytes,
        cpu_total: ProcCpu::delta(cpu_run_start, cpu_run_end),
        cpu_window: ProcCpu::delta(cpu_win_start, cpu_win_end),
        peak_rss_kib: peak_rss_kib(),
        worker_threads,
        built_with_testing: rizzdb_txn::BUILT_WITH_TESTING,
        settings: format!(
            "row_storage=Lsm, lsm.memory_budget={}, durability=Sync, preallocate=default, gc=default",
            opts.budget_bytes
        ),
        sink,
    }
}

/// Options for Section 3 (analytics against DuckDB) of the standing comparison table.
#[derive(Clone, Debug)]
pub struct StandingAnalyticsOpts {
    /// Empty directory for the RizzDB column-primary database.
    pub dir: PathBuf,
    /// Number of `order_lines` rows (`10_000_000` in the standing protocol).
    pub lines: i64,
    /// Data generation seed (`1` in the standing protocol).
    pub seed: u64,
    /// Optional CSV output path so DuckDB loads the exact same rows.
    pub csv: Option<PathBuf>,
    /// Optional directory where untimed `q{1,2,3}.rizzdb.csv` full results are written.
    pub results_dir: Option<PathBuf>,
    /// LSM memory budget in bytes (`4 GiB` in the standing protocol).
    pub budget_bytes: u64,
}

impl Default for StandingAnalyticsOpts {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("standing-analytics"),
            lines: 10_000_000,
            seed: 1,
            csv: None,
            results_dir: None,
            budget_bytes: STANDING_BUDGET_BYTES,
        }
    }
}

/// Report for one RizzDB standing analytics run (Section 3 of `comparison-table.md`).
#[derive(Clone, Debug)]
pub struct StandingAnalyticsReport {
    /// Rows loaded.
    pub lines: i64,
    /// Data seed used.
    pub seed: u64,
    /// Q3 `day >= from_day` filter literal.
    pub from_day: i64,
    /// Bulk load elapsed seconds.
    pub load_secs: f64,
    /// Settle elapsed seconds (no forced full compaction).
    pub settle_secs: f64,
    /// All 6 round timings in milliseconds for `[Q1, Q2, Q3]`.
    pub rounds_ms: [[f64; STANDING_ANALYTICS_ROUNDS]; 3],
    /// Median of rounds 2..=6 (discarding round 1) in milliseconds for `[Q1, Q2, Q3]`.
    pub median_ms: [f64; 3],
    /// Total directory size before close.
    pub dir_bytes: u64,
    /// Non-WAL directory size before close.
    pub dir_non_wal_bytes: u64,
    /// Process CPU time over the full run.
    pub cpu_total: ProcCpu,
    /// Peak RSS in KiB.
    pub peak_rss_kib: u64,
    /// Configured background worker count.
    pub worker_threads: usize,
    /// Whether `testing` feature was enabled.
    pub built_with_testing: bool,
    /// Non-default settings string.
    pub settings: String,
    /// Row counts emitted by `[Q1, Q2, Q3]`.
    pub result_rows: [usize; 3],
}

impl StandingAnalyticsReport {
    /// Serializes the report to JSON.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "system": "rizzdb",
            "lines": self.lines,
            "seed": self.seed,
            "from_day": self.from_day,
            "load_secs": self.load_secs,
            "settle_secs": self.settle_secs,
            "rounds_ms": {
                "q1": self.rounds_ms[0],
                "q2": self.rounds_ms[1],
                "q3": self.rounds_ms[2],
            },
            "median_ms": {
                "q1": self.median_ms[0],
                "q2": self.median_ms[1],
                "q3": self.median_ms[2],
            },
            "dir_bytes": self.dir_bytes,
            "dir_non_wal_bytes": self.dir_non_wal_bytes,
            "cpu_total_user_secs": self.cpu_total.user_secs,
            "cpu_total_sys_secs": self.cpu_total.sys_secs,
            "peak_rss_kib": self.peak_rss_kib,
            "worker_threads": self.worker_threads,
            "built_with_testing": self.built_with_testing,
            "settings": self.settings,
            "result_rows": self.result_rows,
        })
    }

    /// Renders a human-readable summary.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== Standing Analytics: rizzdb (lines={}, seed={}, from_day={}) ===",
            self.lines, self.seed, self.from_day
        );
        let _ = writeln!(
            out,
            "testing={} | workers={} | settings: {}",
            self.built_with_testing, self.worker_threads, self.settings
        );
        let _ = writeln!(
            out,
            "load: {:.2} s | settle: {:.2} s (no forced full compaction)",
            self.load_secs, self.settle_secs
        );
        let _ = writeln!(
            out,
            "Q1-Q3 median of rounds 2..=6 (ms): {:.3}, {:.3}, {:.3}",
            self.median_ms[0], self.median_ms[1], self.median_ms[2]
        );
        let _ = writeln!(
            out,
            "size: total={} B ({:.2} MiB) | non-WAL={} B ({:.2} MiB)",
            self.dir_bytes,
            self.dir_bytes as f64 / (1024.0 * 1024.0),
            self.dir_non_wal_bytes,
            self.dir_non_wal_bytes as f64 / (1024.0 * 1024.0)
        );
        let _ = writeln!(
            out,
            "cpu: user={:.2}s sys={:.2}s | peak_rss={} MiB | result_rows={:?}",
            self.cpu_total.user_secs,
            self.cpu_total.sys_secs,
            self.peak_rss_kib >> 10,
            self.result_rows
        );
        out
    }
}

/// Runs the RizzDB side of Section 3 of the standing comparison table:
/// loads `order_lines` into a column-primary table (4 GiB budget, default executor), settles
/// without forced full compaction, times 6 rounds of `Q1, Q2, Q3` (discarding round 1, taking
/// median of rounds 2..=6), and exports untimed full results CSVs for cross-checking.
///
/// # Panics
///
/// Panics if directories/files cannot be written or an engine error occurs.
pub fn run_rizzdb_standing_analytics(opts: &StandingAnalyticsOpts) -> StandingAnalyticsReport {
    let cpu_start = ProcCpu::sample();
    std::fs::create_dir_all(&opts.dir).expect("create standing analytics dir");
    let vfs = Arc::new(StdVfs::new(&opts.dir).expect("StdVfs"));
    let mut cfg = EngineConfig {
        column_primary_tables: vec!["order_lines".to_owned()],
        ..EngineConfig::default()
    };
    cfg.lsm.memory_budget = opts.budget_bytes;
    let worker_threads = match cfg.maintenance {
        Maintenance::Background { workers } => workers,
        Maintenance::Manual | Maintenance::Executor(_) => 0,
    };
    let engine = Engine::create(vfs, cfg).expect("Engine::create");
    let (tid, _) = engine.create_table(lines_def()).expect("order_lines");

    let mut rng = ChaCha8Rng::seed_from_u64(opts.seed);
    let category = Zipf::new(500, 1.1);
    let from_day = analytics_from_day();

    let mut csv_writer = opts.csv.as_ref().map(|p| {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create csv parent");
        }
        let mut w = std::io::BufWriter::new(std::fs::File::create(p).expect("create csv"));
        writeln!(w, "id,order_id,product,category,qty,price_cents,amount,day").expect("csv header");
        w
    });

    let t_load = Instant::now();
    let mut tx = engine.begin();
    for i in 0..opts.lines {
        let l = analytics_line(i, &mut rng, &category);
        if let Some(w) = csv_writer.as_mut() {
            writeln!(
                w,
                "{},{},{},{},{},{},{},{}",
                l[0], l[1], l[2], l[3], l[4], l[5], l[6], l[7]
            )
            .expect("csv row");
        }
        tx.insert(tid, analytics_row(l)).expect("insert order_line");
        if (i + 1) % 10_000 == 0 {
            tx.commit().expect("commit analytics batch");
            tx = engine.begin();
        }
    }
    tx.commit().expect("commit final analytics batch");
    if let Some(w) = csv_writer.as_mut() {
        w.flush().expect("flush csv");
    }
    let load_secs = t_load.elapsed().as_secs_f64();

    // Settle without forced full compaction (Section 3 common rules).
    let t_settle = Instant::now();
    engine.checkpoint_flushing().expect("checkpoint_flushing");
    engine.gc();
    engine.settle(SETTLE).expect("settle");
    engine.checkpoint().expect("checkpoint");
    let settle_secs = t_settle.elapsed().as_secs_f64();

    // Six rounds of Q1, Q2, Q3 on one thread in one process; discard round 1, median of 5.
    let mut rounds_ms = [[0.0_f64; STANDING_ANALYTICS_ROUNDS]; 3];
    for r in 0..STANDING_ANALYTICS_ROUNDS {
        for (q, query_rounds) in rounds_ms.iter_mut().enumerate() {
            let t0 = Instant::now();
            let res = single_query(&engine, q, from_day);
            query_rounds[r] = t0.elapsed().as_secs_f64() * 1_000.0;
            std::hint::black_box(res.len());
        }
    }
    let mut median_ms = [0.0_f64; 3];
    for (q_rounds, slot) in rounds_ms.iter().zip(median_ms.iter_mut()) {
        let mut tail = [
            q_rounds[1],
            q_rounds[2],
            q_rounds[3],
            q_rounds[4],
            q_rounds[5],
        ];
        tail.sort_by(f64::total_cmp);
        *slot = tail[2];
    }

    // Separate untimed pass for full result cross-check.
    let mut result_rows = [0usize; 3];
    if let Some(res_dir) = &opts.results_dir {
        std::fs::create_dir_all(res_dir).expect("create results dir");
    }
    for (q, slot) in result_rows.iter_mut().enumerate() {
        let rows = single_query(&engine, q, from_day);
        *slot = rows.len();
        if let Some(res_dir) = &opts.results_dir {
            let path = res_dir.join(format!("q{}.rizzdb.csv", q + 1));
            std::fs::write(&path, result_csv(q, &rows)).expect("write result csv");
        }
    }

    let (dir_bytes, dir_non_wal_bytes) = dir_sizes_excluding(&opts.dir, &is_rizzdb_wal_name);
    engine.close().expect("engine close");
    let cpu_end = ProcCpu::sample();

    StandingAnalyticsReport {
        lines: opts.lines,
        seed: opts.seed,
        from_day,
        load_secs,
        settle_secs,
        rounds_ms,
        median_ms,
        dir_bytes,
        dir_non_wal_bytes,
        cpu_total: ProcCpu::delta(cpu_start, cpu_end),
        peak_rss_kib: peak_rss_kib(),
        worker_threads,
        built_with_testing: rizzdb_txn::BUILT_WITH_TESTING,
        settings: format!(
            "column_primary_tables=[order_lines], lsm.memory_budget={}, settle_without_full_compact",
            opts.budget_bytes
        ),
        result_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filler_format_is_decimal_left_padded_with_x_to_100() {
        let f0 = format_filler(0);
        assert_eq!(f0.len(), 100);
        assert!(f0.ends_with('0'));
        assert!(f0[..99].bytes().all(|b| b == b'x'));

        let f42 = format_filler(42);
        assert_eq!(f42.len(), 100);
        assert!(f42.ends_with("42"));
        assert!(f42[..98].bytes().all(|b| b == b'x'));

        let f1m = format_filler(1_000_000);
        assert_eq!(f1m.len(), 100);
        assert!(f1m.ends_with("1000000"));
        assert!(f1m[..93].bytes().all(|b| b == b'x'));
    }

    #[test]
    fn standing_rng_insert_ids_and_determinism() {
        let mut a = StandingRng::new(1, 2, 1_000_000);
        let mut b = StandingRng::new(1, 2, 1_000_000);
        let mut inserts = Vec::new();
        for _ in 0..200 {
            let op_a = a.next_op();
            let op_b = b.next_op();
            assert_eq!(op_a, op_b);
            if let StandingOp::Insert(id) = op_a {
                inserts.push(id);
            }
        }
        assert!(!inserts.is_empty());
        for (n, id) in inserts.iter().enumerate() {
            assert_eq!(*id, 1_000_000 + 2 + 4 * i64::try_from(n).expect("n"));
        }
    }

    #[test]
    fn exact_nearest_rank_percentiles() {
        let vals: Vec<u64> = (1..=1000).collect();
        assert_eq!(nearest_rank_percentile_ns(&vals, 50_000), 500);
        assert_eq!(nearest_rank_percentile_ns(&vals, 99_000), 990);
        assert_eq!(nearest_rank_percentile_ns(&vals, 99_900), 999);
        assert_eq!(nearest_rank_percentile_ns(&[42], 50_000), 42);
        assert_eq!(nearest_rank_percentile_ns(&[42], 99_900), 42);
        assert_eq!(nearest_rank_percentile_ns(&[], 50_000), 0);
    }

    #[test]
    fn rizzdb_standing_oltp_and_analytics_smoke() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let oltp_dir = tmp.path().join("oltp");
        let report = run_rizzdb_oltp(&StandingOltpOpts {
            dir: oltp_dir,
            rows: 200,
            threads: 2,
            seed: 1,
            warmup_secs: 0,
            window_secs: 1,
            step_secs: 1,
            max_window_secs: 1,
            extend_until_flush: false,
            budget_bytes: 16 * 1024 * 1024,
        });
        assert!(report.tx_total > 0);
        assert!(report.dir_bytes > 0);
        assert!(report.to_json()["tx_per_sec"].as_f64().is_some());

        let an_dir = tmp.path().join("analytics");
        let csv_path = tmp.path().join("lines.csv");
        let res_dir = tmp.path().join("results");
        let an = run_rizzdb_standing_analytics(&StandingAnalyticsOpts {
            dir: an_dir,
            lines: 1_500,
            seed: 1,
            csv: Some(csv_path.clone()),
            results_dir: Some(res_dir.clone()),
            budget_bytes: 16 * 1024 * 1024,
        });
        assert_eq!(an.lines, 1_500);
        assert!(csv_path.is_file());
        assert!(res_dir.join("q1.rizzdb.csv").is_file());
        assert!(res_dir.join("q2.rizzdb.csv").is_file());
        assert!(res_dir.join("q3.rizzdb.csv").is_file());
        assert!(an.result_rows[0] == 1);
    }
}
