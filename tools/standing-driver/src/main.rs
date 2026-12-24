//! Single multi-engine driver binary for the standing comparison table
//! (`docs/records/experiments/comparison-table.md`): runs RizzDB, PostgreSQL (Unix socket via `postgres`),
//! and SQLite (in-process via bundled `rusqlite`) using the identical ChaCha8 generator, load,
//! statements, latency accounting, and JSON reporting.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use postgres::{Client, NoTls};
use rizzdb_bench::eshop::peak_rss_kib;
use rizzdb_bench::standing::{
    dir_sizes_excluding, format_filler, run_rizzdb_oltp, run_rizzdb_standing_analytics,
    LatencySummary, OpLatencies, ProcCpu, StandingAnalyticsOpts, StandingOltpOpts,
    StandingOltpReport, StandingOp, StandingRng, STANDING_BUDGET_BYTES, STANDING_INITIAL_ROWS,
    STANDING_LOAD_BATCH,
};
use rusqlite::{params, Connection};

const PHASE_WARMUP: u8 = 0;
const PHASE_MEASURE: u8 = 1;
const PHASE_STOP: u8 = 2;

fn str_arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn u64_arg(args: &[String], name: &str, default: u64) -> u64 {
    str_arg(args, name).map_or(default, |v| {
        v.parse()
            .unwrap_or_else(|e| panic!("invalid {name}={v}: {e}"))
    })
}

fn i64_arg(args: &[String], name: &str, default: i64) -> i64 {
    str_arg(args, name).map_or(default, |v| {
        v.parse()
            .unwrap_or_else(|e| panic!("invalid {name}={v}: {e}"))
    })
}

fn usize_arg(args: &[String], name: &str, default: usize) -> usize {
    str_arg(args, name).map_or(default, |v| {
        v.parse()
            .unwrap_or_else(|e| panic!("invalid {name}={v}: {e}"))
    })
}

fn pg_checkpoints(client: &mut Client) -> u64 {
    // PostgreSQL <= 16 keeps checkpoint counters in pg_stat_bgwriter; PG 17+ moved them to pg_stat_checkpointer.
    if let Ok(row) = client.query_one(
        "SELECT (checkpoints_timed + checkpoints_req)::bigint FROM pg_stat_bgwriter",
        &[],
    ) {
        let v: i64 = row.get(0);
        return u64::try_from(v).unwrap_or(0);
    }
    if let Ok(row) = client.query_one(
        "SELECT (num_timed + num_requested)::bigint FROM pg_stat_checkpointer",
        &[],
    ) {
        let v: i64 = row.get(0);
        return u64::try_from(v).unwrap_or(0);
    }
    0
}

#[allow(clippy::cast_precision_loss)]
fn run_postgres_oltp(
    pg_socket: &str,
    pg_user: &str,
    pg_dbname: &str,
    pg_data_dir: &Path,
    rows: i64,
    threads: usize,
    seed: u64,
    warmup_secs: u64,
    window_secs: u64,
) -> StandingOltpReport {
    let cpu_run_start = ProcCpu::sample();
    let conn_str = format!("host={pg_socket} user={pg_user} dbname={pg_dbname}");
    let mut admin = Client::connect(&conn_str, NoTls).expect("pg admin connect");
    let version: String = admin
        .query_one("SELECT version()", &[])
        .expect("pg version")
        .get(0);

    admin
        .batch_execute(
            "DROP TABLE IF EXISTS accounts;
             CREATE TABLE accounts(
                 id BIGINT PRIMARY KEY,
                 balance BIGINT NOT NULL,
                 filler TEXT NOT NULL
             );",
        )
        .expect("pg create accounts");

    // Bulk load in 1,000-row transactions.
    let t_load = Instant::now();
    let ins_stmt = admin
        .prepare("INSERT INTO accounts VALUES ($1, 0, $2)")
        .expect("pg prepare load insert");
    let mut id = 0i64;
    while id < rows {
        let end = (id + STANDING_LOAD_BATCH).min(rows);
        let mut tx = admin.transaction().expect("pg begin load");
        for cur in id..end {
            let filler = format_filler(cur);
            tx.execute(&ins_stmt, &[&cur, &filler])
                .expect("pg load insert");
        }
        tx.commit().expect("pg commit load");
        id = end;
    }
    let load_secs = t_load.elapsed().as_secs_f64();

    // Post-load CHECKPOINT and VACUUM ANALYZE.
    let t_settle = Instant::now();
    admin.batch_execute("CHECKPOINT;").expect("pg checkpoint");
    admin
        .batch_execute("VACUUM ANALYZE accounts;")
        .expect("pg vacuum analyze");
    let settle_secs = t_settle.elapsed().as_secs_f64();

    let phase = Arc::new(AtomicU8::new(PHASE_WARMUP));
    let barrier = Arc::new(Barrier::new(threads + 1));
    let mut handles = Vec::with_capacity(threads);

    for t in 0..threads {
        let conn_str = conn_str.clone();
        let phase = Arc::clone(&phase);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut client = Client::connect(&conn_str, NoTls).expect("pg worker connect");
            let sel = client
                .prepare("SELECT balance FROM accounts WHERE id = $1")
                .expect("pg prep select");
            let upd = client
                .prepare("UPDATE accounts SET balance = balance + 1 WHERE id = $1")
                .expect("pg prep update");
            let ins = client
                .prepare("INSERT INTO accounts VALUES ($1, 0, $2)")
                .expect("pg prep insert");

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
                match op {
                    StandingOp::Read(key_id) => {
                        let row = client.query_one(&sel, &[&key_id]).expect("pg select");
                        let b: i64 = row.get(0);
                        sink = sink.wrapping_add(b);
                    }
                    StandingOp::Update(key_id) => {
                        let n = client.execute(&upd, &[&key_id]).expect("pg update");
                        assert_eq!(n, 1, "pg update row count");
                    }
                    StandingOp::Insert(new_id) => {
                        let filler = format_filler(new_id);
                        let n = client
                            .execute(&ins, &[&new_id, &filler])
                            .expect("pg insert");
                        assert_eq!(n, 1, "pg insert row count");
                    }
                }
                let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let end_phase = phase.load(Ordering::Acquire);
                if cur_phase == PHASE_MEASURE && end_phase == PHASE_MEASURE {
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

    barrier.wait();
    let t_warm = Instant::now();
    if warmup_secs > 0 {
        std::thread::sleep(Duration::from_secs(warmup_secs));
    }
    let warmup_elapsed = t_warm.elapsed().as_secs_f64();

    let lsn_start: String = admin
        .query_one("SELECT pg_current_wal_lsn()::text", &[])
        .expect("pg start lsn")
        .get(0);
    let ckpt_start = pg_checkpoints(&mut admin);
    let cpu_win_start = ProcCpu::sample();
    let t_win = Instant::now();
    phase.store(PHASE_MEASURE, Ordering::Release);

    if window_secs > 0 {
        std::thread::sleep(Duration::from_secs(window_secs));
    }
    phase.store(PHASE_STOP, Ordering::Release);
    let window_elapsed = t_win.elapsed().as_secs_f64().max(1e-9);
    let cpu_win_end = ProcCpu::sample();

    let wal_diff: i64 = admin
        .query_one(
            &format!("SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), '{lsn_start}'::pg_lsn)::bigint"),
            &[],
        )
        .expect("pg wal diff")
        .get(0);
    let ckpt_end = pg_checkpoints(&mut admin);

    let mut all_reads = Vec::new();
    let mut all_updates = Vec::new();
    let mut all_inserts = Vec::new();
    let mut sink = 0i64;
    for h in handles {
        let (r, u, i, s) = h.join().expect("pg worker join");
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
    let (dir_bytes, dir_non_wal_bytes) = dir_sizes_excluding(pg_data_dir, &|n| n == "pg_wal");
    let cpu_run_end = ProcCpu::sample();

    StandingOltpReport {
        system: "postgres".to_owned(),
        version,
        threads,
        seed,
        rows,
        load_secs,
        settle_secs,
        warmup_secs: warmup_elapsed,
        window_secs: window_elapsed,
        window_target_secs: window_secs,
        no_flush_in_window: false,
        tx_total,
        tx_per_sec: tx_total as f64 / window_elapsed,
        write_conflicts: 0,
        pooled,
        by_op,
        flushes: 0,
        compactions: 0,
        checkpoints: ckpt_end.saturating_sub(ckpt_start),
        gc_passes: 0,
        wal_window_bytes: u64::try_from(wal_diff).unwrap_or(0),
        wal_retained_bytes: dir_bytes.saturating_sub(dir_non_wal_bytes),
        dir_bytes,
        dir_non_wal_bytes,
        cpu_total: ProcCpu::delta(cpu_run_start, cpu_run_end),
        cpu_window: ProcCpu::delta(cpu_win_start, cpu_win_end),
        peak_rss_kib: peak_rss_kib(),
        worker_threads: 0,
        built_with_testing: rizzdb_txn::BUILT_WITH_TESTING,
        settings: "shared_buffers=4GB, fsync=on, synchronous_commit=on, full_page_writes=on, unix_socket, prepared, autocommit".to_owned(),
        sink,
    }
}

#[allow(clippy::cast_precision_loss)]
fn run_sqlite_oltp(
    dir: &Path,
    rows: i64,
    seed: u64,
    warmup_secs: u64,
    window_secs: u64,
) -> StandingOltpReport {
    let cpu_run_start = ProcCpu::sample();
    std::fs::create_dir_all(dir).expect("create sqlite dir");
    let db_path = dir.join("accounts.db");
    let mut conn = Connection::open(&db_path).expect("sqlite open");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA cache_size = -4194304;
         CREATE TABLE accounts(
             id INTEGER PRIMARY KEY,
             balance INTEGER NOT NULL,
             filler TEXT NOT NULL
         );",
    )
    .expect("sqlite pragmas and ddl");

    // Bulk load in 1,000-row transactions.
    let t_load = Instant::now();
    let mut id = 0i64;
    while id < rows {
        let end = (id + STANDING_LOAD_BATCH).min(rows);
        let tx = conn.transaction().expect("sqlite begin load");
        {
            let mut stmt = tx
                .prepare_cached("INSERT INTO accounts VALUES (?1, 0, ?2)")
                .expect("sqlite prep load");
            for cur in id..end {
                let filler = format_filler(cur);
                stmt.execute(params![cur, filler])
                    .expect("sqlite load insert");
            }
        }
        tx.commit().expect("sqlite commit load");
        id = end;
    }
    let load_secs = t_load.elapsed().as_secs_f64();

    // Post-load checkpoint(TRUNCATE) and ANALYZE.
    let t_settle = Instant::now();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); ANALYZE;")
        .expect("sqlite checkpoint and analyze");
    let settle_secs = t_settle.elapsed().as_secs_f64();

    let mut sel = conn
        .prepare("SELECT balance FROM accounts WHERE id = ?1")
        .expect("sqlite prep select");
    let mut upd = conn
        .prepare("UPDATE accounts SET balance = balance + 1 WHERE id = ?1")
        .expect("sqlite prep update");
    let mut ins = conn
        .prepare("INSERT INTO accounts VALUES (?1, 0, ?2)")
        .expect("sqlite prep insert");

    let mut rng = StandingRng::new(seed, 0, rows);
    let mut read_lats = Vec::with_capacity(65_536);
    let mut update_lats = Vec::with_capacity(65_536);
    let mut insert_lats = Vec::with_capacity(16_384);
    let mut sink = 0i64;

    // Warm-up phase.
    let t_warm = Instant::now();
    let warm_deadline = t_warm + Duration::from_secs(warmup_secs);
    while Instant::now() < warm_deadline {
        match rng.next_op() {
            StandingOp::Read(key_id) => {
                let b: i64 = sel
                    .query_row(params![key_id], |r| r.get(0))
                    .expect("sqlite warm select");
                sink = sink.wrapping_add(b);
            }
            StandingOp::Update(key_id) => {
                let n = upd.execute(params![key_id]).expect("sqlite warm update");
                assert_eq!(n, 1);
            }
            StandingOp::Insert(new_id) => {
                let filler = format_filler(new_id);
                let n = ins
                    .execute(params![new_id, filler])
                    .expect("sqlite warm insert");
                assert_eq!(n, 1);
            }
        }
    }
    let warmup_elapsed = t_warm.elapsed().as_secs_f64();

    // Measured window.
    let cpu_win_start = ProcCpu::sample();
    let t_win = Instant::now();
    let win_deadline = t_win + Duration::from_secs(window_secs);
    while Instant::now() < win_deadline {
        let op = rng.next_op();
        let t0 = Instant::now();
        match op {
            StandingOp::Read(key_id) => {
                let b: i64 = sel
                    .query_row(params![key_id], |r| r.get(0))
                    .expect("sqlite select");
                sink = sink.wrapping_add(b);
            }
            StandingOp::Update(key_id) => {
                let n = upd.execute(params![key_id]).expect("sqlite update");
                assert_eq!(n, 1);
            }
            StandingOp::Insert(new_id) => {
                let filler = format_filler(new_id);
                let n = ins.execute(params![new_id, filler]).expect("sqlite insert");
                assert_eq!(n, 1);
            }
        }
        let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        match op {
            StandingOp::Read(_) => read_lats.push(elapsed_ns),
            StandingOp::Update(_) => update_lats.push(elapsed_ns),
            StandingOp::Insert(_) => insert_lats.push(elapsed_ns),
        }
    }
    let window_elapsed = t_win.elapsed().as_secs_f64().max(1e-9);
    let cpu_win_end = ProcCpu::sample();

    let mut pooled_lats =
        Vec::with_capacity(read_lats.len() + update_lats.len() + insert_lats.len());
    pooled_lats.extend_from_slice(&read_lats);
    pooled_lats.extend_from_slice(&update_lats);
    pooled_lats.extend_from_slice(&insert_lats);

    let pooled = LatencySummary::from_nanos(&mut pooled_lats);
    let by_op = OpLatencies {
        read: LatencySummary::from_nanos(&mut read_lats),
        update: LatencySummary::from_nanos(&mut update_lats),
        insert: LatencySummary::from_nanos(&mut insert_lats),
    };
    let tx_total = u64::try_from(pooled.count).unwrap_or(0);

    // Measure directory sizes before closing connection (no extra checkpoint/settling).
    let (dir_bytes, dir_non_wal_bytes) =
        dir_sizes_excluding(dir, &|n| n.ends_with("-wal") || n.ends_with("-shm"));
    drop(sel);
    drop(upd);
    drop(ins);
    drop(conn);
    let cpu_run_end = ProcCpu::sample();

    StandingOltpReport {
        system: "sqlite".to_owned(),
        version: format!("sqlite {} (rusqlite bundled)", rusqlite::version()),
        threads: 1,
        seed,
        rows,
        load_secs,
        settle_secs,
        warmup_secs: warmup_elapsed,
        window_secs: window_elapsed,
        window_target_secs: window_secs,
        no_flush_in_window: false,
        tx_total,
        tx_per_sec: tx_total as f64 / window_elapsed,
        write_conflicts: 0,
        pooled,
        by_op,
        flushes: 0,
        compactions: 0,
        checkpoints: 0,
        gc_passes: 0,
        wal_window_bytes: 0,
        wal_retained_bytes: dir_bytes.saturating_sub(dir_non_wal_bytes),
        dir_bytes,
        dir_non_wal_bytes,
        cpu_total: ProcCpu::delta(cpu_run_start, cpu_run_end),
        cpu_window: ProcCpu::delta(cpu_win_start, cpu_win_end),
        peak_rss_kib: peak_rss_kib(),
        worker_threads: 0,
        built_with_testing: rizzdb_txn::BUILT_WITH_TESTING,
        settings: "journal_mode=WAL, synchronous=FULL, cache_size=-4194304, prepared, autocommit"
            .to_owned(),
        sink,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("oltp") => {
            let system = str_arg(&args, "--system").expect("--system rizzdb|postgres|sqlite");
            let dir = PathBuf::from(str_arg(&args, "--dir").expect("--dir DIR"));
            let rows = i64_arg(&args, "--rows", STANDING_INITIAL_ROWS);
            let threads = usize_arg(&args, "--threads", if system == "sqlite" { 1 } else { 4 });
            let seed = u64_arg(&args, "--seed", 1);
            let warmup_secs = u64_arg(&args, "--warmup", 30);
            let window_secs = u64_arg(&args, "--window", 120);
            let step_secs = u64_arg(&args, "--step", 120);
            let max_window_secs = u64_arg(&args, "--max-window", 600);
            let budget_bytes = u64_arg(&args, "--budget-bytes", STANDING_BUDGET_BYTES);
            let extend_until_flush = u64_arg(&args, "--extend-until-flush", 1) != 0;

            let report = match system.as_str() {
                "rizzdb" => run_rizzdb_oltp(&StandingOltpOpts {
                    dir,
                    rows,
                    threads,
                    seed,
                    warmup_secs,
                    window_secs,
                    step_secs,
                    max_window_secs,
                    extend_until_flush,
                    budget_bytes,
                }),
                "postgres" => {
                    let pg_socket = str_arg(&args, "--pg-socket")
                        .unwrap_or_else(|| "/var/run/postgresql".into());
                    let pg_user = str_arg(&args, "--pg-user").unwrap_or_else(|| "postgres".into());
                    let pg_dbname = str_arg(&args, "--pg-dbname").unwrap_or_else(|| "bench".into());
                    run_postgres_oltp(
                        &pg_socket,
                        &pg_user,
                        &pg_dbname,
                        &dir,
                        rows,
                        threads,
                        seed,
                        warmup_secs,
                        window_secs,
                    )
                }
                "sqlite" => run_sqlite_oltp(&dir, rows, seed, warmup_secs, window_secs),
                other => panic!("unknown --system {other}"),
            };

            print!("{}", report.render());
            if let Some(out_json) = str_arg(&args, "--out-json") {
                let text = serde_json::to_string_pretty(&report.to_json()).expect("serialize json");
                std::fs::write(&out_json, text + "\n").expect("write --out-json");
            }
        }
        Some("analytics") => {
            let dir = PathBuf::from(str_arg(&args, "--dir").expect("--dir DIR"));
            let lines = i64_arg(&args, "--lines", 10_000_000);
            let seed = u64_arg(&args, "--seed", 1);
            let csv = str_arg(&args, "--csv").map(PathBuf::from);
            let results_dir = str_arg(&args, "--results").map(PathBuf::from);
            let budget_bytes = u64_arg(&args, "--budget-bytes", STANDING_BUDGET_BYTES);
            let report = run_rizzdb_standing_analytics(&StandingAnalyticsOpts {
                dir,
                lines,
                seed,
                csv,
                results_dir,
                budget_bytes,
            });
            print!("{}", report.render());
            if let Some(out_json) = str_arg(&args, "--out-json") {
                let text = serde_json::to_string_pretty(&report.to_json()).expect("serialize json");
                std::fs::write(&out_json, text + "\n").expect("write --out-json");
            }
        }
        Some("version") => {
            println!("rizzdb_testing={}", rizzdb_txn::BUILT_WITH_TESTING);
            println!("sqlite={}", rusqlite::version());
        }
        _ => {
            eprintln!("usage: rizzdb-standing-driver oltp|analytics|version [flags]");
            std::process::exit(2);
        }
    }
}
