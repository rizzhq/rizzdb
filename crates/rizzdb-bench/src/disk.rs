//! The real-disk commit measurement (Phase 10 spec, "Group commit decision"; RFC question 8):
//! `StdVfs` on a real directory, saturated and paced single-row commits, the validity gate
//! and the Phase 20 exit criterion 2 check.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::validation::Validator;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{DataType, Value};
use rizzdb_txn::Engine;

use crate::experiments::{lock_lines, percentile};

/// One run of the real-disk commit measurement (Phase 10 spec, "Group commit decision").
#[derive(Debug, Default, Clone)]
pub struct DiskRun {
    /// Writer threads.
    pub writers: usize,
    /// Commits per second achieved.
    pub commits_per_s: f64,
    /// `commit()` call p50 / p99 / p99.9.
    pub commit: [Duration; 3],
    /// Commit-section hold mean and p99 (log2 bucket upper bound).
    pub section: [Duration; 2],
    /// `sync_data` p50 / mean / p99.
    pub sync: [Duration; 3],
    /// Longest `commit()` call.
    pub commit_max: Duration,
    /// `commit()` calls that took 100 ms or more.
    pub slow_commits: usize,
    /// Commits per writer, fewest and most (unequal shares under a saturated, unfair commit
    /// mutex show writer starvation; review of items 6b–10, finding 2).
    pub per_writer: [usize; 2],
    /// Mean wait for the commit mutex (from asking to holding it).
    pub commit_wait_mean: Duration,
    /// Longest commit-section hold during the run (upper bound of its log2 bucket): a
    /// `commit()` far longer than this waited through many other writers' sections.
    pub section_max: Duration,
    /// Checkpoints written during the run.
    pub checkpoints: usize,
    /// Phase 20 (group commit): commits per WAL `sync_data` during the run (mean group size;
    /// 1 without grouping).
    pub group_size: f64,
    /// Phase 20 item 4: the run's slowest commit taken apart, and the commits of 100 ms or
    /// more by dominating part (prepare, section wait, sequence, visible wait).
    pub slow: rizzdb_txn::anatomy::SlowCommits,
    /// LSM write stalls during the run, and the flushes and compactions.
    pub stalls: u64,
    /// Flushes and compactions during the run.
    pub flushes: [u64; 2],
}

/// The real-disk commit measurement and its outcome.
#[derive(Debug, Default)]
pub struct DiskReport {
    /// CPU, and the device and file system of the directory (from `/proc/mounts`).
    pub environment: String,
    /// Validity gate: `sync_data` p50 at W = 1 with small rows, and with 16 KiB rows.
    pub gate_sync_p50: [Duration; 2],
    /// Whether the device seems to honor `fsync` (gate passed).
    pub valid: bool,
    /// Why the gate tripped, if it did.
    pub gate_reason: Option<String>,
    /// A: saturated runs, W in {1, 2, 4, 8, 16}.
    pub saturated: Vec<DiskRun>,
    /// B: 8 writers paced at 1 000 commits/s in total.
    pub paced: DiskRun,
    /// Phase 20 exit criterion 2, per target met or missed.
    pub outcome: String,
    /// WAL preallocation: segments taken over from a prepared spare at rollover (the zero-fill
    /// off the commit path).
    pub spares_used: u64,
}

fn disk_table(name: &str) -> rizzdb_core::TableDefInput {
    let col = |name: &str, data_type| rizzdb_core::ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    rizzdb_core::TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("k", DataType::Int64),
            col("v", DataType::Int64),
            col("pad", DataType::Text),
        ],
        primary_key: vec![rizzdb_core::ColumnId::ZERO],
    }
}

fn disk_row(k: i64, v: i64, pad: &Arc<str>) -> rizzdb_core::Row {
    rizzdb_core::Row::new(vec![
        Value::Int64(k),
        Value::Int64(v),
        Value::Text(pad.clone()),
    ])
}

/// The environment of one [`disk_run`].
struct DiskEnv<'a> {
    engine: &'a Engine,
    /// Drained every 100 ms by the control thread, so its queue (pushed inside the commit
    /// section) stays short (review of items 6b–10, finding 4).
    validator: Mutex<&'a mut Validator>,
    /// Whether the control thread writes a checkpoint every 10 s.
    checkpoints: bool,
}

/// Single-row updates on `table`'s keys `0..keys`, each writer its own key range (no
/// conflicts), with GC every 100 ms and a checkpoint every 10 s (if enabled); paced at `rate`
/// commits/s in total if given.
#[allow(clippy::cast_precision_loss)]
fn disk_run(
    env: &DiskEnv<'_>,
    table: rizzdb_core::TableId,
    keys: i64,
    writers: usize,
    window: Duration,
    rate: Option<f64>,
    pad: &Arc<str>,
) -> DiskRun {
    let engine = env.engine;
    let locks0 = engine.lock_stats();
    let _ = engine.take_slow_commits();
    let lsm0 = engine.lsm_stats();
    let sync0 = engine.wal_sync_stats().expect("not poisoned");
    let done = AtomicBool::new(false);
    let samples: Mutex<Vec<Duration>> = Mutex::new(Vec::new());
    let per_writer: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    let checkpoints = std::sync::atomic::AtomicUsize::new(0);
    let started = Instant::now();
    std::thread::scope(|scope| {
        for w in 0..writers {
            let (done, samples, per_writer) = (&done, &samples, &per_writer);
            scope.spawn(move || {
                let span = keys / writers as i64;
                let lo = w as i64 * span;
                let mut rng = ChaCha8Rng::seed_from_u64(w as u64);
                let interval = rate.map(|r| Duration::from_secs_f64(writers as f64 / r));
                // Paced writers start staggered by `interval / writers`, so the total rate
                // arrives evenly instead of in bursts of `writers` commits.
                let mut intended = Instant::now()
                    + interval.map_or(Duration::ZERO, |i| i.mul_f64(w as f64 / writers as f64));
                let mut local = Vec::new();
                while !done.load(Ordering::Acquire) {
                    if let Some(interval) = interval {
                        intended += interval;
                        if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                    }
                    let k = lo + rng.random_range(0..span.max(1));
                    let mut tx = engine.begin();
                    let (rid, old) = tx
                        .get_by_pk(table, &[Value::Int64(k)])
                        .expect("read")
                        .expect("loaded");
                    let Value::Int64(v) = old.values()[1] else {
                        panic!("v")
                    };
                    tx.update(table, rid, disk_row(k, v + 1, pad))
                        .expect("update");
                    let t = Instant::now();
                    tx.commit().expect("commit");
                    local.push(t.elapsed());
                }
                per_writer.lock().expect("per writer").push(local.len());
                samples.lock().expect("samples").extend(local);
            });
        }
        scope.spawn(|| {
            let mut last_ckpt = Instant::now();
            let mut validator = env.validator.lock().expect("validator");
            while started.elapsed() < window {
                std::thread::sleep(Duration::from_millis(100));
                validator.drain();
                engine.gc();
                if env.checkpoints && last_ckpt.elapsed() >= Duration::from_secs(10) {
                    engine.checkpoint().expect("checkpoint");
                    checkpoints.fetch_add(1, Ordering::Relaxed);
                    last_ckpt = Instant::now();
                }
            }
            done.store(true, Ordering::Release);
        });
    });
    let elapsed = started.elapsed().as_secs_f64();
    let samples = samples.into_inner().expect("samples");
    let per_writer = per_writer.into_inner().expect("per writer");
    let sync = engine.wal_sync_stats().expect("not poisoned").since(&sync0);
    let lines = lock_lines(&locks0, engine.lock_stats());
    let commit_line = lines.iter().find(|l| l.class == "Commit");
    let section = commit_line.map_or([Duration::ZERO; 2], |l| [l.hold_mean, l.hold[1]]);
    DiskRun {
        writers,
        commits_per_s: samples.len() as f64 / elapsed,
        commit: [
            percentile(&samples, 50.0),
            percentile(&samples, 99.0),
            percentile(&samples, 99.9),
        ],
        section,
        sync: [sync.quantile(0.5), sync.mean(), sync.quantile(0.99)],
        commit_max: samples.iter().max().copied().unwrap_or_default(),
        slow_commits: samples
            .iter()
            .filter(|d| **d >= Duration::from_millis(100))
            .count(),
        per_writer: [
            per_writer.iter().min().copied().unwrap_or(0),
            per_writer.iter().max().copied().unwrap_or(0),
        ],
        commit_wait_mean: commit_line.map_or(Duration::ZERO, |l| l.wait[0]),
        section_max: commit_line
            .and_then(|l| l.histogram.last())
            .map_or(Duration::ZERO, |(us, _)| Duration::from_micros(*us)),
        checkpoints: checkpoints.into_inner(),
        group_size: samples.len() as f64 / (sync.count.max(1) as f64),
        slow: engine.take_slow_commits(),
        stalls: engine.lsm_stats().stalls - lsm0.stalls,
        flushes: [
            engine.lsm_stats().flushes - lsm0.flushes,
            engine.lsm_stats().compactions - lsm0.compactions,
        ],
    }
}

/// CPU count and architecture, and the mount (device, file system, options) holding `dir`.
#[allow(clippy::disallowed_methods)] // the harness reads /proc, not engine code
fn environment(dir: &std::path::Path) -> String {
    let cpus = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mount = std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 4 && dir.starts_with(f[1])).then(|| {
                let options: String = f[3].chars().take(60).collect();
                (
                    f[1].len(),
                    format!("{} on {} type {} ({options})", f[0], f[1], f[2]),
                )
            })
        })
        .max_by_key(|(len, _)| *len)
        .map_or_else(|| "unknown mount".to_owned(), |(_, m)| m);
    format!("{cpus} CPUs ({}), {mount}", std::env::consts::ARCH)
}

/// The validity gate: `None` when the device honors `fdatasync`, else why not.
///
/// With the device's raw fdatasync p50 from `fio` (Phase 18 spec, "fsync gate"), the run is
/// valid when that p50 is at least 20 µs (faster acknowledgements do not reach stable media)
/// and the WAL's `sync_data` p50 at W = 1 (`small`) is at least half of it. Without it, the
/// Phase 10 gate: `small` at least 50 µs and 16 KiB rows (`big`) more than 10 % slower. The
/// Phase 10 gate misjudges latency-bound network disks (GCP smoke run, 2026-11-14).
pub fn gate(small: Duration, big: Duration, fio_p50: Option<Duration>) -> Option<String> {
    if let Some(fio) = fio_p50 {
        return if fio < Duration::from_micros(20) {
            Some(format!("fio fdatasync p50 {fio:?} < 20 µs"))
        } else if small.as_secs_f64() < 0.5 * fio.as_secs_f64() {
            Some(format!(
                "sync_data p50 at W = 1 {small:?} < half of fio's fdatasync p50 {fio:?}"
            ))
        } else {
            None
        };
    }
    let (p_small, p_big) = (small.as_secs_f64(), big.as_secs_f64());
    if small < Duration::from_micros(50) {
        Some(format!("sync_data p50 at W = 1 is {small:?} < 50 µs"))
    } else if (p_big - p_small).abs() <= 0.1 * p_small {
        Some(format!(
            "16 KiB rows: sync_data p50 {big:?} within 10 % of {small:?}"
        ))
    } else {
        None
    }
}

/// Phase 20 exit criterion 2 on one device: W = 16 commits/s at least 4 × W = 1, B (8 writers
/// paced at 1 000/s) p99 at most 2 ms, no `commit()` of 100 ms or more in any run. (Phase 10's
/// group-commit decision rule, and its fsync share, ended with ADR 0023.)
fn exit_2(saturated: &[DiskRun], paced: &DiskRun) -> String {
    let (w1, w16) = (&saturated[0], &saturated[saturated.len() - 1]);
    let scaling = w16.commits_per_s / w1.commits_per_s.max(1e-9);
    let slow: usize = saturated
        .iter()
        .chain([paced])
        .map(|r| r.slow_commits)
        .sum();
    let parts = [
        (
            scaling >= 4.0,
            format!("W = 16 / W = 1 = {scaling:.2} (target >= 4)"),
        ),
        (
            paced.commit[1] <= Duration::from_millis(2),
            format!("B p99 {:?} (target <= 2 ms; NVMe)", paced.commit[1]),
        ),
        (slow == 0, format!("{slow} commits >= 100 ms (target 0)")),
    ];
    parts
        .iter()
        .map(|(ok, text)| format!("{} {text}", if *ok { "met:" } else { "MISSED:" }))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The real-disk commit measurement (Phase 10 spec, "Group commit decision"): `StdVfs` in
/// `dir` (a real directory, not tmpfs), a 100 000-row table; the validity gate first, then
/// A (saturated, W in {1, 2, 4, 8, 16}, `seconds` each) and B (8 writers paced at 1 000
/// commits/s, `paced_seconds`), and the exit 2 check. With `checkpoints` false the control
/// thread writes no checkpoint during the runs (the attribution run of review finding 2). With
/// `preallocate` the WAL segments are preallocated (Phase 20 exit 6, `--preallocate`).
///
/// # Panics
///
/// On engine errors.
#[cfg(unix)]
#[allow(clippy::too_many_lines)]
pub fn commit_disk(
    dir: &std::path::Path,
    seconds: u64,
    paced_seconds: u64,
    checkpoints: bool,
    fio_p50: Option<Duration>,
    preallocate: bool,
) -> DiskReport {
    let vfs = Arc::new(rizzdb_log::StdVfs::new(dir).expect("directory"));
    // Phase 20 item 4: a background executor runs the storage tasks (flushes, compactions,
    // checkpoints of the LSM tables) and prepares preallocated WAL segments, as a server would;
    // without one, committers help a stalled table themselves (p20-commit-1: 500 ms commits at
    // W = 16 on NVMe, every writer once).
    let executor: Arc<dyn rizzdb_txn::Executor> = rizzdb_txn::WorkerPool::new(2);
    let mut config = rizzdb_txn::EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Executor(executor.clone()),
        lock_stats: true,
        lsm: crate::workload::bench_lsm(),
        ..rizzdb_txn::EngineConfig::default()
    };
    config.wal_preallocation = if preallocate {
        rizzdb_txn::WalPreallocation::On
    } else {
        rizzdb_txn::WalPreallocation::Off
    };
    let engine = Engine::create(vfs, config).expect("create (the directory must be empty)");
    let mut validator = Validator::attach(&engine);
    let (items, _) = engine.create_table(disk_table("kv")).expect("table");
    let (padded, _) = engine.create_table(disk_table("padded")).expect("table");
    let small: Arc<str> = Arc::from("");
    let big: Arc<str> = Arc::from("x".repeat(16 << 10));
    const ROWS: i64 = 100_000;
    for chunk in 0..ROWS / 1_000 {
        let mut tx = engine.begin();
        for k in chunk * 1_000..(chunk + 1) * 1_000 {
            tx.insert(items, disk_row(k, 0, &small)).expect("insert");
        }
        tx.commit().expect("load");
    }
    let mut tx = engine.begin();
    for k in 0..100 {
        tx.insert(padded, disk_row(k, 0, &big)).expect("insert");
    }
    tx.commit().expect("load");
    engine.checkpoint().expect("checkpoint");
    validator.drain();
    let env = DiskEnv {
        engine: &engine,
        validator: Mutex::new(&mut validator),
        checkpoints,
    };
    let window = Duration::from_secs(seconds);
    // Validity gate (review finding 6): W = 1 with small rows, then with 16 KiB rows.
    let gate_window = Duration::from_secs(seconds.min(5));
    let small_run = disk_run(&env, items, ROWS, 1, gate_window, None, &small);
    let big_run = disk_run(&env, padded, 100, 1, gate_window, None, &big);
    let mut report = DiskReport {
        environment: environment(dir),
        gate_sync_p50: [small_run.sync[0], big_run.sync[0]],
        ..DiskReport::default()
    };
    report.gate_reason = gate(small_run.sync[0], big_run.sync[0], fio_p50);
    report.valid = report.gate_reason.is_none();
    for writers in [1, 2, 4, 8, 16] {
        let run = disk_run(&env, items, ROWS, writers, window, None, &small);
        println!("A W={writers}: {run:?}");
        report.saturated.push(run);
    }
    report.paced = disk_run(
        &env,
        items,
        ROWS,
        8,
        Duration::from_secs(paced_seconds),
        Some(1_000.0),
        &small,
    );
    println!("B: {:?}", report.paced);
    report.outcome = if report.valid {
        exit_2(&report.saturated, &report.paced)
    } else {
        "nothing decided: the device does not seem to honor fsync (validity gate)".to_owned()
    };
    report.spares_used = engine.wal_spares_used().unwrap_or(0);
    report
}

#[cfg(test)]
mod tests {
    use super::gate;
    use std::time::Duration;

    const US: fn(u64) -> Duration = Duration::from_micros;

    #[test]
    fn fio_gate_accepts_honest_devices_and_rejects_fast_acknowledgements() {
        // Local NVMe and pd-balanced of the smoke run: valid, although 16 KiB rows on pd are
        // within 10 % (the Phase 10 gate's false rejection).
        assert_eq!(gate(US(209), US(303), Some(US(90))), None);
        assert_eq!(gate(US(803), US(835), Some(US(930))), None);
        assert!(
            gate(US(803), US(835), None).is_some(),
            "Phase 10 gate without fio"
        );
        // A write-back cache acknowledging in microseconds.
        assert!(gate(US(60), US(90), Some(US(8))).is_some());
        // The WAL syncs far faster than the raw device: something skips the flush.
        assert!(gate(US(30), US(40), Some(US(200))).is_some());
    }
}
