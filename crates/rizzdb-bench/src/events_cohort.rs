//! Repeatable `bitmapist`-style event & retention cohort benchmark.
//!
//! Measures:
//! 1. High-rate batched event marking (`EventStore::mark_batch`) durably into RizzDB
//! 2. Roaring set-algebra popcounts (`COUNT`, `AND`, `OR`, `XOR`, `AND NOT`, multi-bucket `OR`)
//! 3. Full `num_cohorts × window` retention cohort matrix (`EventStore::cohort`)
//! 4. Equivalent SQL cohort cell query on the exact same underlying RizzDB table

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rizzdb_events::{CohortQuery, EventExpr, EventStore};
use rizzdb_log::StdVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Durability, Engine, EngineConfig, Maintenance, RowStorage};

/// Configuration for `rizzdb-experiment events-cohort`.
#[derive(Clone, Debug)]
pub struct EventsCohortOpts {
    /// Empty directory on disk for the benchmark database.
    pub dir: PathBuf,
    /// Number of simulated users.
    pub users: usize,
    /// Number of weekly cohorts (`0..cohorts`).
    pub cohorts: usize,
    /// Retention window in weeks (`0..window`).
    pub window: usize,
    /// Number of marks per `mark_batch` transaction.
    pub batch_size: usize,
    /// Iterations for roaring set-algebra and cohort latency measurements.
    pub reps: usize,
    /// Underlying table storage layout.
    pub storage: RowStorage,
}

impl Default for EventsCohortOpts {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            users: 20_000,
            cohorts: 12,
            window: 8,
            batch_size: 2_000,
            reps: 200,
            storage: RowStorage::Lsm,
        }
    }
}

/// Measured report from [`run_events_cohort`].
#[derive(Clone, Debug)]
pub struct EventsCohortReport {
    /// Total distinct marks written durably.
    pub total_marks: usize,
    /// Throughput of batched `Durability::Sync` event marking (marks/sec).
    pub mark_batch_ops_per_sec: f64,
    /// Throughput of batched `Durability::Async` event marking + final `flush()` (marks/sec).
    pub mark_batch_async_ops_per_sec: f64,
    /// Single-event `COUNT` median latency (µs).
    pub count_p50_us: f64,
    /// Two-event `AND` popcount median latency (µs).
    pub and_p50_us: f64,
    /// Two-event `OR` popcount median latency (µs).
    pub or_p50_us: f64,
    /// Two-event `XOR` popcount median latency (µs).
    pub xor_p50_us: f64,
    /// Two-event `AND NOT` popcount median latency (µs).
    pub andnot_p50_us: f64,
    /// Full `cohorts × window` retention table median latency (µs).
    pub cohort_p50_us: f64,
    /// Full `cohorts × window` retention table p99 latency (µs).
    pub cohort_p99_us: f64,
    /// SQL `SUM(card)` query latency on the chunk table (µs).
    pub sql_sum_card_us: f64,
    /// Time to reopen `EventStore` from persisted roaring chunks (ms).
    pub reopen_ms: f64,
    /// Checksum of cohort retained counts (prevents dead-code elimination).
    pub checksum: u64,
}

impl EventsCohortReport {
    /// Human-readable report (starts with `build_header()` including `testing: on|off`).
    pub fn render(&self, opts: &EventsCohortOpts) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{}", crate::build_header());
        let _ = writeln!(
            out,
            "events-cohort: storage={:?} users={} cohorts={} window={} marks={}",
            opts.storage, opts.users, opts.cohorts, opts.window, self.total_marks
        );
        let _ = writeln!(
            out,
            "  mark_batch (Sync): {:>10.0} marks/s",
            self.mark_batch_ops_per_sec
        );
        let _ = writeln!(
            out,
            "  mark_batch (Async):{:>10.0} marks/s",
            self.mark_batch_async_ops_per_sec
        );
        let _ = writeln!(out, "  count (p50):       {:>10.2} us", self.count_p50_us);
        let _ = writeln!(out, "  AND   (p50):       {:>10.2} us", self.and_p50_us);
        let _ = writeln!(out, "  OR    (p50):       {:>10.2} us", self.or_p50_us);
        let _ = writeln!(out, "  XOR   (p50):       {:>10.2} us", self.xor_p50_us);
        let _ = writeln!(out, "  ANDNOT(p50):       {:>10.2} us", self.andnot_p50_us);
        let _ = writeln!(
            out,
            "  cohort {}x{} (p50): {:>10.2} us  (p99: {:.2} us)",
            opts.cohorts, opts.window, self.cohort_p50_us, self.cohort_p99_us
        );
        let _ = writeln!(
            out,
            "  sql SUM(card):     {:>10.2} us  (reopen: {:.2} ms, checksum={})",
            self.sql_sum_card_us, self.reopen_ms, self.checksum
        );
        out
    }
}

fn percentile_us(samples_ns: &mut [u64], pct: f64) -> f64 {
    if samples_ns.is_empty() {
        return 0.0;
    }
    samples_ns.sort_unstable();
    let idx = (((samples_ns.len() - 1) as f64) * pct).round() as usize;
    samples_ns[idx.min(samples_ns.len() - 1)] as f64 / 1_000.0
}

fn bench_op(reps: usize, mut f: impl FnMut() -> u64) -> (f64, f64, u64) {
    let mut samples = Vec::with_capacity(reps);
    let mut acc = 0u64;
    for _ in 0..reps {
        let t0 = Instant::now();
        acc = acc.wrapping_add(f());
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    let p50 = percentile_us(&mut samples, 0.50);
    let p99 = percentile_us(&mut samples, 0.99);
    (p50, p99, acc)
}

/// Runs the `events-cohort` benchmark in `opts.dir`.
pub fn run_events_cohort(opts: &EventsCohortOpts) -> EventsCohortReport {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(&opts.dir).expect("StdVfs::new"));
    let mut cfg = EngineConfig {
        row_storage: opts.storage,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 4 * 1024 * 1024;
    let engine = Arc::new(Engine::create(vfs, cfg.clone()).expect("Engine::create"));
    let store = EventStore::open(Arc::clone(&engine), "events").expect("EventStore::open");

    // Generate deterministic synthetic signup + active + paid marks across cohorts.
    let mut all_marks: Vec<(&'static str, i64, u64)> = Vec::new();
    let cohorts_i64 = opts.cohorts.max(1) as i64;
    for u in 0..opts.users as u64 {
        let signup_week = (u % cohorts_i64 as u64) as i64;
        all_marks.push(("signup", signup_week, u));
        all_marks.push(("active", signup_week, u));
        // Synthetic decaying retention across subsequent weeks.
        let mut h = u.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
        for w in 1..opts.window as i64 {
            h ^= h >> 30;
            h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            if (h % 100) < (60u64.saturating_sub((w as u64) * 6)) {
                all_marks.push(("active", signup_week + w, u));
                if (h >> 8) % 5 == 0 {
                    all_marks.push(("paid", signup_week + w, u));
                }
            }
        }
    }

    let t_load = Instant::now();
    let mut total_marks = 0usize;
    let chunk_sz = opts.batch_size.max(1);
    for chunk in all_marks.chunks(chunk_sz) {
        total_marks += store.mark_batch(chunk).expect("mark_batch");
    }
    let load_secs = t_load.elapsed().as_secs_f64().max(1e-9);
    let mark_batch_ops_per_sec = total_marks as f64 / load_secs;

    // Also measure Durability::Async + final flush() on a separate chunk table.
    let store_async = EventStore::open(Arc::clone(&engine), "events_async")
        .expect("EventStore::open async")
        .with_durability(Durability::Async);
    let t_async = Instant::now();
    let mut async_marks = 0usize;
    for chunk in all_marks.chunks(chunk_sz) {
        async_marks += store_async.mark_batch(chunk).expect("mark_batch async");
    }
    store_async.flush().expect("store_async.flush");
    let async_secs = t_async.elapsed().as_secs_f64().max(1e-9);
    assert_eq!(async_marks, total_marks);
    let mark_batch_async_ops_per_sec = async_marks as f64 / async_secs;
    drop(store_async);

    let e_signup0 = EventExpr::event("signup", 0);
    let e_active1 = EventExpr::event("active", 1);
    let e_paid1 = EventExpr::event("paid", 1);
    let e_and = e_signup0.clone().and(e_active1.clone());
    let e_or = e_signup0.clone().or(e_active1.clone());
    let e_xor = e_signup0.clone().xor(e_active1.clone());
    let e_andnot = e_signup0.clone().and_not(e_paid1);

    let (count_p50_us, _, c0) = bench_op(opts.reps, || store.count(&e_signup0).expect("count"));
    let (and_p50_us, _, c1) = bench_op(opts.reps, || store.count(&e_and).expect("count and"));
    let (or_p50_us, _, c2) = bench_op(opts.reps, || store.count(&e_or).expect("count or"));
    let (xor_p50_us, _, c3) = bench_op(opts.reps, || store.count(&e_xor).expect("count xor"));
    let (andnot_p50_us, _, c4) =
        bench_op(opts.reps, || store.count(&e_andnot).expect("count andnot"));

    let cohort_q = CohortQuery {
        base_event: "signup".to_owned(),
        target_event: "active".to_owned(),
        start_bucket: 0,
        num_cohorts: opts.cohorts,
        window: opts.window,
    };
    let (cohort_p50_us, cohort_p99_us, c5) = bench_op(opts.reps, || {
        let tbl = store.cohort(&cohort_q).expect("cohort");
        tbl.rows
            .iter()
            .flat_map(|r| r.retained.iter().copied())
            .sum::<u64>()
    });

    // Verify SQL interoperability on the compact chunk table.
    let t_sql = Instant::now();
    let sql_res = execute_sql(
        &engine,
        "SELECT SUM(card) FROM events WHERE event = 'signup' AND bucket = 0",
    )
    .expect("SQL SUM(card)");
    let sql_sum_card_us = t_sql.elapsed().as_nanos() as f64 / 1_000.0;
    let sql_cnt = match sql_res {
        SqlResult::Query(rs) => match rs.to_rows().first().and_then(|r| r.first()) {
            Some(rizzdb_core::Value::Int64(n)) => *n as u64,
            other => panic!("unexpected SQL count: {other:?}"),
        },
        other => panic!("expected Query, got {other:?}"),
    };
    let expected_signup0 = store.count(&e_signup0).expect("count signup0");
    assert_eq!(
        sql_cnt, expected_signup0,
        "EventStore count must match SQL SUM(card)"
    );

    drop(store);
    Arc::try_unwrap(engine)
        .expect("sole engine owner")
        .close()
        .expect("engine close");

    // Measure EventStore::open rebuild latency from persisted roaring chunks.
    let vfs2: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(&opts.dir).expect("StdVfs::new"));
    let engine2 = Arc::new(Engine::open(vfs2, cfg).expect("Engine::open"));
    let t_reopen = Instant::now();
    let reopened = EventStore::open(Arc::clone(&engine2), "events").expect("EventStore::open 2");
    let reopen_ms = t_reopen.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        reopened.count(&e_signup0).expect("reopened count"),
        expected_signup0
    );
    drop(reopened);
    Arc::try_unwrap(engine2)
        .expect("sole engine owner")
        .close()
        .expect("engine2 close");

    EventsCohortReport {
        total_marks,
        mark_batch_ops_per_sec,
        mark_batch_async_ops_per_sec,
        count_p50_us,
        and_p50_us,
        or_p50_us,
        xor_p50_us,
        andnot_p50_us,
        cohort_p50_us,
        cohort_p99_us,
        sql_sum_card_us,
        reopen_ms,
        checksum: c0 ^ c1 ^ c2 ^ c3 ^ c4 ^ c5,
    }
}
