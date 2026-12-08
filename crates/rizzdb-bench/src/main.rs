//! `rizzdb-experiment <run> [options]`: experiment and benchmark subcommands.
//!
//! Runs: `correctness --rows N --seconds S`.

// The bench measures with `Instant::now` (measurement code).
#![allow(clippy::print_stdout, clippy::print_stderr, clippy::disallowed_methods)]

#[cfg(feature = "verify")]
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "verify")]
use std::time::Instant;

#[cfg(feature = "verify")]
use rizzdb_bench::workload::{WorkloadConfig, engine_config, run, setup};
use rizzdb_log::SimVfs;
#[cfg(feature = "verify")]
use rizzdb_txn::{Engine, WorkerPool};

fn arg(name: &str, default: u64) -> u64 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map_or(default, |v| v.parse().expect("number"))
}

/// Exits 2 with one line when the run needs the `verify` feature and this build lacks it.
fn needs_verify(run: &str) {
    if !cfg!(feature = "verify") {
        eprintln!("{run}: needs the verify feature (cargo build --features verify)");
        std::process::exit(2);
    }
}

#[cfg(feature = "verify")]
fn correctness() {
    let rows = i64::try_from(arg("--rows", 1_000_000)).expect("rows");
    let seconds = arg("--seconds", 3_600);
    let executor = WorkerPool::new(2);
    let engine = Engine::create(
        Arc::new(SimVfs::new(arg("--seed", 1))),
        engine_config(Some(executor.clone())),
    )
    .expect("create");
    let t = Instant::now();
    let commits = setup(&engine, rows, arg("--seed", 1));
    println!(
        "setup: {rows} rows loaded and representations built in {:?}",
        t.elapsed()
    );
    let cfg = WorkloadConfig {
        duration: Duration::from_secs(seconds),
        seed: arg("--seed", 1),
        #[allow(clippy::cast_precision_loss)]
        commit_rate: Some(arg("--commit-rate", 2_000) as f64).filter(|r| *r > 0.0),
        ..WorkloadConfig::default()
    };
    let report = run(&engine, rows, &cfg, commits);
    println!("run: {:?}\n{:#?}", report.elapsed, report.counters);
    for (secs, rss, pending) in &report.memory {
        if secs % 60 < 5 {
            println!("t={secs}s rss={} MiB oracle-pending={pending}", rss >> 20);
        }
    }
    match &report.divergence {
        None => println!(
            "shadow oracle: {} observations checked, 0 divergences",
            report.checked
        ),
        Some(e) => {
            eprintln!("shadow oracle: {e}");
            std::process::exit(1);
        }
    }
    println!("index stats: {:#?}", engine.index_stats());
    drop(engine);
    assert!(
        executor.panics().is_empty(),
        "maintenance panicked: {:?}",
        executor.panics()
    );
}

/// `--storage lsm|reference|column` (default: reference, the P0 harness's storage).
fn storage() -> rizzdb_txn::RowStorage {
    let args: Vec<String> = std::env::args().collect();
    let value = args
        .iter()
        .position(|a| a == "--storage")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    rizzdb_bench::parse_storage(value, rizzdb_txn::RowStorage::Reference)
}

#[cfg(feature = "verify")]
fn crash() {
    let rows = i64::try_from(arg("--rows", 20_000)).expect("rows");
    let iterations = usize::try_from(arg("--iterations", 20)).expect("iterations");
    let storage = storage();
    let t = Instant::now();
    // `--async-percent P` makes P % of the driver's commits `Durability::Async`.
    #[allow(clippy::cast_precision_loss)]
    let async_ratio = arg("--async-percent", 0).min(100) as f64 / 100.0;
    let stats = rizzdb_bench::crash::crash_loop_durability(
        rows,
        iterations,
        arg("--seed", 1),
        storage,
        async_ratio,
        // `--preallocate` preallocates the WAL segments.
        flag("--preallocate"),
        // The backup stream runs unless `--no-backups`.
        !flag("--no-backups"),
    );
    println!(
        "crash loop ({rows} rows, {storage:?}) in {:?}: {stats:#?}",
        t.elapsed()
    );
}

/// `recovery` (reference storage: rebuild timing); with `--storage lsm|column`, the loaded
/// against forced rebuild pair, `--runs` times (`--dirty-updates N`: the large-D run).
fn recovery() {
    let rows = i64::try_from(arg("--rows", 1_000_000)).expect("rows");
    let seed = arg("--seed", 1);
    if storage().is_lsm() {
        let dirty = usize::try_from(arg("--dirty-updates", 0)).expect("updates");
        for run in 0..arg("--runs", 1) {
            let r = rizzdb_bench::recovery::recovery_loaded_vs_rebuilt(
                rows,
                dirty,
                seed + run,
                storage(),
            );
            println!("run {}: {r:#?}", run + 1);
            // Without `verify` only the loaded arm runs: its times, no ratio, no verdict.
            #[cfg(feature = "verify")]
            println!(
                "verdict: loaded {:?}, rebuilt {:?}, ratio {:.3} ({})",
                r.loaded.covered,
                r.rebuilt.covered,
                r.ratio,
                if r.ratio <= 0.5 {
                    "ok, ≤ 0.5"
                } else {
                    "ABOVE 0.5"
                }
            );
        }
        return;
    }
    let times = rizzdb_bench::recovery::recovery_times(rows, 10_000, seed);
    println!("{times:#?}");
}

/// Whether a flag without a value is given (`--preallocate`).
fn flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

/// A positive count given as `name N` (`None` if absent).
fn count_arg(name: &str) -> Option<usize> {
    str_arg(name).map(|v| {
        let n: usize = v.parse().expect("a count");
        assert!(n > 0, "{name} must be positive");
        n
    })
}

fn str_arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// `eshop --dir D [--products P] [--seconds S] [--clients C] [--rate R] [--analytics 0|1]`:
/// the e-shop workload on `StdVfs` in an empty directory.
fn eshop(seed: u64) {
    use rizzdb_bench::eshop;
    let dir = str_arg("--dir").expect("--dir <empty directory on a real disk>");
    let vfs =
        std::sync::Arc::new(rizzdb_log::StdVfs::new(std::path::Path::new(&dir)).expect("dir"));
    // The default configuration (maintenance, WAL preallocation and GC on) with the bench's LSM
    // settings; the measured run calls no `gc()`, `checkpoint()` or `maintain*`.
    let engine = rizzdb_txn::Engine::create(
        vfs,
        eshop::config(rizzdb_txn::EngineConfig {
            lock_stats: true,
            ..rizzdb_txn::EngineConfig::default()
        }),
    )
    .expect("create (the directory must be empty)");
    let products = i64::try_from(arg("--products", 200_000)).expect("products");
    let t0 = std::time::Instant::now();
    let shop = eshop::setup(&engine, products, seed);
    engine.checkpoint().expect("checkpoint after load");
    let load = t0.elapsed();
    let opts = eshop::EshopOpts {
        products,
        seconds: str_arg("--seconds").map_or(120.0, |s| s.parse().expect("--seconds")),
        clients: usize::try_from(arg("--clients", 8)).expect("clients"),
        rate: str_arg("--rate").map(|r| r.parse().expect("--rate")),
        analytics: arg("--analytics", 1) != 0,
        // `--analytics-rate R` paces the analytics thread.
        analytics_rate: str_arg("--analytics-rate").map(|r| r.parse().expect("--analytics-rate")),
        seed,
        ..eshop::EshopOpts::default()
    };
    let report = eshop::run(&engine, &shop, &opts);
    print!("{}", eshop::render(&report, load));
    println!(
        "lock holds p99.9: {:?}",
        engine
            .lock_stats()
            .iter()
            .map(|(c, s)| (c, s.hold_quantile(0.999)))
            .collect::<Vec<_>>()
    );
    // After the measured run, apart from it: the engine settles, then closes.
    let t = std::time::Instant::now();
    let settled = engine
        .settle(rizzdb_bench::experiments::SETTLE)
        .expect("the engine settles");
    let settle = t.elapsed();
    let t = std::time::Instant::now();
    engine.close().expect("close");
    println!(
        "after the run: settle {:.3} s ({}), close {:.3} s",
        settle.as_secs_f64(),
        if settled { "settled" } else { "timed out" },
        t.elapsed().as_secs_f64()
    );
}

/// `eshop-analytics --dir D --lines N [--csv F] [--results R] [--reuse [--only-query Q]]`:
/// analytics comparison. `--results R` writes each query's full result to
/// `R/q{1,2,3}.rizzdb.csv`, and with `--csv` the DuckDB SQL writing DuckDB's to
/// `R/q{1,2,3}.duckdb.csv` (`D/duckdb-results.sql`), for `scripts/bench/compare-results.py`.
fn eshop_analytics(seed: u64) {
    use rizzdb_bench::eshop;
    let dir = str_arg("--dir").expect("--dir <empty directory>");
    let lines = i64::try_from(arg("--lines", 10_000_000)).expect("lines");
    let csv = str_arg("--csv");
    let results = str_arg("--results");
    // `--only-query Q` (1-3, with `--reuse`) runs query Q's warm passes alone (no cold pass), so
    // a profile of the process samples Q alone.
    let only = str_arg("--only-query").map(|q| {
        let q: usize = q.parse().expect("--only-query 1|2|3");
        assert!((1..=3).contains(&q), "--only-query 1|2|3, not {q}");
        assert!(flag("--reuse"), "--only-query needs --reuse");
        q - 1
    });
    // `--reuse` times the queries over an earlier run's database in `--dir`, without loading
    // (also used on the gateway in suite `q3-profile`).
    let report = if flag("--reuse") {
        eshop::analytics_reuse(std::path::Path::new(&dir), lines, only)
    } else {
        eshop::analytics(
            std::path::Path::new(&dir),
            lines,
            csv.as_deref().map(std::path::Path::new),
            seed,
        )
    };
    println!("{report:#?}");
    if let Some(q) = only {
        println!(
            "only query: Q{} (warm passes only; the other queries' fields are zero)",
            q + 1
        );
    }
    print!("{}", report.counter_lines());
    if let Some(r) = &results {
        for path in eshop::write_results(std::path::Path::new(r), &report, only) {
            println!("result csv: {}", path.display());
        }
    }
    if let Some(csv) = csv {
        // The runner feeds these to the DuckDB CLI (same literal, same order).
        let sql = std::path::Path::new(&dir).join("duckdb-load.sql");
        std::fs::write(&sql, eshop::duckdb_sql(&csv, report.from_day)).expect("sql");
        let q = std::path::Path::new(&dir).join("duckdb-queries.sql");
        std::fs::write(&q, eshop::duckdb_queries(report.from_day)).expect("sql");
        println!("duckdb sql: {} {}", sql.display(), q.display());
        if let Some(r) = &results {
            let rs = std::path::Path::new(&dir).join("duckdb-results.sql");
            std::fs::write(&rs, eshop::duckdb_results_sql(r, report.from_day)).expect("sql");
            println!("duckdb results sql: {}", rs.display());
        }
    }
}

fn seconds(name: &str, default: u64) -> Duration {
    Duration::from_secs(arg(name, default))
}

fn rows() -> i64 {
    i64::try_from(arg("--rows", 1_000_000)).expect("rows")
}

/// `--lsm standard|tiny` (default standard): the LSM settings of every engine of the run,
/// printed with the results.
fn lsm_settings() {
    let args: Vec<String> = std::env::args().collect();
    let config = match args
        .iter()
        .position(|a| a == "--lsm")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
    {
        None | Some("standard") => rizzdb_txn::LsmConfig::standard(),
        Some("tiny") => rizzdb_txn::LsmConfig::tiny(),
        Some(other) => panic!("--lsm standard|tiny, not {other}"),
    };
    assert!(rizzdb_bench::workload::set_bench_lsm(config));
    println!("lsm config: {:?}", rizzdb_bench::workload::bench_lsm());
}

fn main() {
    use rizzdb_bench::experiments;
    use rizzdb_bench::validation::VALIDATION;
    // The build and its effective settings head every run.
    println!("{}", rizzdb_bench::build_header());
    lsm_settings();
    let seed = arg("--seed", 1);
    match std::env::args().nth(1).as_deref() {
        Some("v3") => {
            println!("{VALIDATION}");
            experiments::v3(rows(), seed);
        }
        Some("v2") => {
            println!("{VALIDATION}");
            let window = seconds("--seconds", 30);
            #[allow(clippy::cast_precision_loss)]
            let rate = arg("--rate", 10_000) as f64;
            let (engine, executor, _vfs) = experiments::background_engine(rows(), seed);
            let r = experiments::v2(&engine, rows(), rate, window, seed);
            if !r.sustained() {
                for lower in [5_000.0, 2_000.0, 1_000.0, 500.0] {
                    if experiments::v2(&engine, rows(), lower, window, seed).sustained() {
                        break;
                    }
                }
            }
            drop(engine);
            assert!(executor.panics().is_empty(), "{:?}", executor.panics());
        }
        Some("latency") => {
            println!("{VALIDATION}");
            #[allow(clippy::cast_precision_loss)]
            let rate = arg("--commit-rate", 1_000) as f64;
            let lock_stats = arg("--lock-stats", 1) != 0;
            let args: Vec<String> = std::env::args().collect();
            let value = |name: &str| {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
            };
            // `--representations index`: the index alone; every mode with representations is
            // index-only.
            let mode = match (value("--maintenance"), value("--representations")) {
                (_, Some("0")) => experiments::LatencyMode::Control,
                (_, Some("index")) => experiments::LatencyMode::IndexOnly,
                (_, Some(other)) if other != "1" => {
                    panic!("--representations 0|1|index, not {other}")
                }
                (Some("heavy"), _) => experiments::LatencyMode::Heavy,
                (None | Some("standard"), _) => experiments::LatencyMode::Standard,
                (Some(other), _) => panic!("--maintenance standard|heavy, not {other}"),
            };
            let opts = experiments::LatencyOptions {
                storage: storage(),
                segment_size: value("--segment-size").map(|v| v.parse().expect("bytes")),
                checkpoint_every: seconds("--checkpoint-seconds", 10),
                l0_phase: usize::try_from(arg("--l0-phase", 0)).expect("phase"),
                // Equal work: the window ends after `--commits N` commits (`--seconds` is then
                // ignored); checkpoints and gc rounds by commit count.
                commits: count_arg("--commits"),
                checkpoint_commits: count_arg("--checkpoint-commits"),
                gc_commits: count_arg("--gc-commits"),
            };
            experiments::latency_with(
                rows(),
                seconds("--seconds", 60),
                rate,
                seed,
                lock_stats,
                mode,
                &opts,
            );
        }
        Some("commit-disk") => {
            println!("{VALIDATION}");
            let args: Vec<String> = std::env::args().collect();
            let dir = args
                .iter()
                .position(|a| a == "--dir")
                .and_then(|i| args.get(i + 1))
                .expect("--dir <empty directory on a real disk>");
            let report = rizzdb_bench::disk::commit_disk(
                std::path::Path::new(dir),
                arg("--seconds", 20),
                arg("--paced-seconds", 60),
                arg("--checkpoints", 1) != 0,
                // The device's raw fdatasync p50 from fio, for the validity gate.
                args.iter()
                    .position(|a| a == "--fio-p50-us")
                    .and_then(|i| args.get(i + 1))
                    .map(|v| std::time::Duration::from_micros(v.parse().expect("--fio-p50-us"))),
                // Preallocated (zero-filled) WAL segments.
                flag("--preallocate"),
            );
            println!("commit-disk: {report:#?}");
        }
        Some("new-values") => {
            let n = i64::try_from(arg("--commits", 1_000_000)).expect("commits");
            experiments::new_values(n);
        }
        Some("lsm-reads") => {
            let ops = usize::try_from(arg("--ops", 20_000)).expect("ops");
            // `--unsettled` reads after a tenth of the rows was updated, with no settle or
            // flushing checkpoint; only the tables with a level 0 (LSM and column-primary).
            // `--unsettled-updates N`: N such rounds, each flushed (reported).
            let unsettled = match count_arg("--unsettled-updates") {
                Some(n) => experiments::Unsettled::FlushedUpdates(n),
                None if flag("--unsettled") => experiments::Unsettled::Updates,
                None => experiments::Unsettled::Settled,
            };
            // Include a column-primary table (its own kinds only).
            for storage in [
                rizzdb_txn::RowStorage::Reference,
                rizzdb_txn::RowStorage::Lsm,
                rizzdb_txn::RowStorage::Column,
            ] {
                if unsettled != experiments::Unsettled::Settled && !storage.is_lsm() {
                    continue;
                }
                experiments::lsm_reads_with(rows(), ops, seed, storage, unsettled);
            }
        }
        Some("facet-sel") => {
            // `--iterations K`: timed passes per path and point. `--multi`: the three bitmap
            // columns as one three-position index.
            let iterations = usize::try_from(arg("--iterations", 5)).expect("iterations");
            if let Err(e) = experiments::facet_sel(rows(), iterations, seed, flag("--multi")) {
                eprintln!("facet-sel: {e}");
                std::process::exit(2);
            }
        }
        Some("drop-column") => {
            // `--runs N` runs (seeds `seed..seed + N`). Its result check reads runs through the
            // test support (`verify`).
            needs_verify("drop-column");
            #[cfg(feature = "verify")]
            for run in 0..arg("--runs", 1) {
                experiments::drop_column(rows(), seed + run);
            }
        }
        Some("column-scan") => {
            // `--runs N` runs (seeds `seed..seed + N`).
            for run in 0..arg("--runs", 1) {
                experiments::column_scan(rows(), seed + run);
            }
        }
        Some("help-tail") => {
            let n = usize::try_from(arg("--commits", 3_000_000)).expect("commits");
            experiments::help_tail(n, seed);
        }
        Some("facet-plan") => {
            // `facet_plan` over seven positions against one (local only).
            let engine = rizzdb_txn::Engine::create(
                std::sync::Arc::new(SimVfs::new(seed)),
                rizzdb_bench::eshop::config(rizzdb_txn::EngineConfig {
                    maintenance: rizzdb_txn::Maintenance::Manual,
                    ..rizzdb_txn::EngineConfig::default()
                }),
            )
            .expect("create");
            let products = i64::try_from(arg("--products", 200_000)).expect("products");
            let shop = rizzdb_bench::eshop::setup(&engine, products, seed);
            let report = rizzdb_bench::eshop::facet_plan_measure(
                &engine,
                &shop,
                usize::try_from(arg("--ops", 20_000)).expect("ops"),
                usize::try_from(arg("--rounds", 7)).expect("rounds"),
            );
            println!("{report:#?}");
        }
        Some("eshop") => eshop(seed),
        Some("eshop-analytics") => eshop_analytics(seed),
        Some("scan-costs") => {
            // The analytics cost model's constants and Q3's per-step breakdown (local and suite
            // `q3-profile`). Reports the gated kernel counters (`verify`).
            needs_verify("scan-costs");
            #[cfg(feature = "verify")]
            {
                let dir = str_arg("--dir").expect("--dir <empty directory>");
                let costs = rizzdb_bench::scan_costs::scan_costs(
                    std::path::Path::new(&dir),
                    i64::try_from(arg("--lines", 2_000_000)).expect("lines"),
                    usize::try_from(arg("--reps", 7)).expect("reps"),
                    seed,
                );
                println!("{costs:#?}");
                print!("{}", costs.q3.table());
            }
        }
        Some("manifest-install") => {
            // Local release benchmark: one flush install's time with about 10 and about
            // `--runs R` runs in other tables.
            let r = rizzdb_bench::manifest_install::manifest_install(
                usize::try_from(arg("--runs", 2_000)).expect("runs"),
                usize::try_from(arg("--installs", 200)).expect("installs"),
                seed,
            );
            println!(
                "manifest-install: median with {} other runs {:?}, with {} {:?}: ratio {:.2} ({})",
                r.small.other_runs,
                r.small.flush[0],
                r.large.other_runs,
                r.large.flush[0],
                r.median_ratio,
                if r.median_ratio <= 2.0 {
                    "ok, ≤ 2"
                } else {
                    "ABOVE 2"
                }
            );
        }
        Some("backup") => {
            // `--backups N` backups in a row of a loaded LSM database on `StdVfs` under
            // `--commit-rate`, a window of equal length without, and a restore check. Every
            // export copies.
            let dir = str_arg("--dir").expect("--dir <empty directory on a real disk>");
            let dest = str_arg("--dest").expect("--dest <directory for the backups>");
            #[allow(clippy::cast_precision_loss)]
            let opts = rizzdb_bench::backup::BackupBenchOpts {
                rows: rows(),
                commit_rate: arg("--commit-rate", 100) as f64,
                backups: usize::try_from(arg("--backups", 20)).expect("backups"),
                seed,
            };
            let report = rizzdb_bench::backup::backup_bench(
                std::path::Path::new(&dir),
                std::path::Path::new(&dest),
                &opts,
            );
            print!("{}", report.render());
        }
        Some("correctness") => {
            needs_verify("correctness");
            #[cfg(feature = "verify")]
            correctness();
        }
        Some("crash") => {
            needs_verify("crash");
            #[cfg(feature = "verify")]
            crash();
        }
        Some("oltp-embedded") => {
            let dir = str_arg("--dir").expect("--dir <empty directory on a real disk>");
            let args: Vec<String> = std::env::args().collect();
            let storage_val = args
                .iter()
                .position(|a| a == "--storage")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str);
            let opts = rizzdb_bench::oltp_embedded::OltpEmbeddedOpts {
                rows: usize::try_from(arg("--rows", 100_000)).expect("rows"),
                reads: usize::try_from(arg("--reads", 100_000)).expect("reads"),
                scans: usize::try_from(arg("--scans", 10_000)).expect("scans"),
                sync_ops: usize::try_from(arg("--sync-ops", 3_000)).expect("sync-ops"),
                async_ops: usize::try_from(arg("--async-ops", 30_000)).expect("async-ops"),
                storage: rizzdb_bench::parse_storage(storage_val, rizzdb_txn::RowStorage::Lsm),
                seed,
            };
            let report =
                rizzdb_bench::oltp_embedded::run_oltp_embedded(std::path::Path::new(&dir), &opts);
            if flag("--json") {
                println!("{}", report.render_json());
            } else {
                print!("{}", report.render());
            }
        }
        Some("events-cohort") => {
            let dir = str_arg("--dir").expect("--dir <empty directory on a real disk>");
            let args: Vec<String> = std::env::args().collect();
            let storage_val = args
                .iter()
                .position(|a| a == "--storage")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str);
            let opts = rizzdb_bench::events_cohort::EventsCohortOpts {
                dir: std::path::PathBuf::from(dir),
                users: usize::try_from(arg("--users", 20_000)).expect("users"),
                cohorts: usize::try_from(arg("--cohorts", 12)).expect("cohorts"),
                window: usize::try_from(arg("--window", 8)).expect("window"),
                batch_size: usize::try_from(arg("--batch", 2_000)).expect("batch"),
                reps: usize::try_from(arg("--reps", 200)).expect("reps"),
                storage: rizzdb_bench::parse_storage(storage_val, rizzdb_txn::RowStorage::Lsm),
            };
            let report = rizzdb_bench::events_cohort::run_events_cohort(&opts);
            print!("{}", report.render(&opts));
        }
        Some("recovery") => recovery(),
        _ => {
            eprintln!(
                "usage: rizzdb-experiment backup|correctness|crash|recovery|v2|v3|latency|commit-disk|new-values|lsm-reads|facet-sel|help-tail|column-scan|drop-column|eshop|eshop-analytics|scan-costs|facet-plan|manifest-install|oltp-embedded [--products P] [--clients C] [--lines N] [--csv F] [--results R] [--reuse] [--only-query 1|2|3] [--fio-p50-us X] [--ops N] [--commits N] [--dir D] [--checkpoints 0|1] [--paced-seconds S] [--rate R] [--analytics-rate R] [--rows N] [--reads N] [--scans N] [--sync-ops N] [--async-ops N] [--json] [--seconds S] [--iterations K] [--multi] [--reps K] [--rounds K] [--commit-rate R] [--seed X] [--async-percent P] [--preallocate] [--storage lsm|reference|column] [--lsm standard|tiny] [--lock-stats 0|1] [--maintenance standard|heavy] [--representations 0|1|index] [--segment-size BYTES] [--checkpoint-seconds S] [--l0-phase K] [--runs N] [--dirty-updates N] [--commits N] [--checkpoint-commits N] [--gc-commits N] [--unsettled] [--unsettled-updates N] [--installs N] [--dest D] [--backups N] [--no-backups]"
            );
            std::process::exit(2);
        }
    }
}
