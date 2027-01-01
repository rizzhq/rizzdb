//! The `backup` measurement (docs/internals/storage-and-wal.md): a loaded LSM
//! database on `StdVfs` under paced commits, a series of online backups into separate
//! directories, then a window of the same length without backups, and a restore check.
//!
//! Timeline (finding L8): load and settle; two paced writers start; the **backups window** runs
//! `backups` backups in a row into `dest/backup-<i>`; the source's rows at the last backup's `T`
//! are read (between the windows, under a pin taken before that backup, so `read_at(T)` stays
//! above the version horizon); the **window without backups** runs as long as the backups
//! window; the writers stop. Then the last backup is opened (the restore time), must recover to
//! exactly `T`, and its rows must equal the source's at `T`. Commits are attributed to a window
//! by their start.
//!
//! Gates of exit 8 the report states: no `commit()` of 100 ms or more during the backups
//! (criterion 2's bound). The linked-bytes gate is cut (copy-only export, the spec's cut-list
//! item 1): every byte is copied.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::Value;
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_txn::{BackupOptions, BackupReport, Engine, RowStorage, WorkerPool};

use crate::data::{ITEMS, Zipf, gen_row};
use crate::experiments::{SETTLE, percentile};
use crate::workload::{Representations, engine_config, setup_reps};

/// The parameters of [`backup_bench`].
#[derive(Clone, Debug)]
pub struct BackupBenchOpts {
    /// Rows loaded into the LSM table `items` (with the category index).
    pub rows: i64,
    /// Commits per second of the two writers together.
    pub commit_rate: f64,
    /// Backups in the backups window.
    pub backups: usize,
    /// The load's and the writers' seed.
    pub seed: u64,
    /// Unmeasured writer warm-up before the backups window starts (`1 s` in the CLI benchmark).
    pub warmup: Duration,
    /// Minimum commits that must start and finish inside each window before closing it (`0` in the
    /// CLI benchmark so `with` and `without` have exact equal wall-clock length; `>= 1` in small
    /// smoke tests to synchronize on commit events rather than wall-clock scheduling).
    pub min_window_commits: usize,
}

/// One backup of the series.
#[derive(Clone, Debug)]
pub struct BackupLine {
    /// The `Engine::backup` call.
    pub duration: Duration,
    /// The seal's hold of the commit section (the anatomy's longest `Seal` hold during the
    /// call; zero if lock statistics are off).
    pub seal_hold: Duration,
    /// The engine's report.
    pub report: BackupReport,
}

/// The commits of one window.
#[derive(Clone, Debug, Default)]
pub struct WindowLine {
    /// The window's length.
    pub length: Duration,
    /// Commits that started in it (committed or not).
    pub commits: usize,
    /// Commits that failed (conflicts between the two writers; none expected otherwise).
    pub failed: usize,
    /// `commit()` call p50, p99 and maximum.
    pub commit: [Duration; 3],
    /// `commit()` calls of 100 ms or more.
    pub slow: usize,
}

/// What [`backup_bench`] measured.
#[derive(Clone, Debug, Default)]
pub struct BackupBenchReport {
    /// The load, its settle and checkpoint.
    pub load: Duration,
    /// The backups, in order.
    pub backups: Vec<BackupLine>,
    /// The window with backups.
    pub with: WindowLine,
    /// The window of equal length without backups.
    pub without: WindowLine,
    /// `Engine::open` of the last backup.
    pub restore: Duration,
    /// The rows of the restore (equal to the source's at `T`).
    pub restore_rows: usize,
}

impl BackupBenchReport {
    /// The report's lines: per backup, then the windows, the restore and the gate's verdict.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let _ = writeln!(out, "load: {:.1} s", self.load.as_secs_f64());
        for (i, b) in self.backups.iter().enumerate() {
            let r = &b.report;
            let _ = writeln!(
                out,
                "backup {i}: {:.1} ms, seal hold {:.3} ms, T {}, files {}, segments {}, \
                 copied {} B, held retired {} B",
                ms(b.duration),
                ms(b.seal_hold),
                r.backup_ts,
                r.files,
                r.wal_segments,
                r.copied_bytes,
                r.held_retired_bytes
            );
        }
        let sorted = |f: fn(&BackupLine) -> Duration| {
            let v: Vec<Duration> = self.backups.iter().map(f).collect();
            [
                percentile(&v, 50.0),
                v.iter().max().copied().unwrap_or_default(),
            ]
        };
        let [d50, dmax] = sorted(|b| b.duration);
        let [s50, smax] = sorted(|b| b.seal_hold);
        let copied: u64 = self.backups.iter().map(|b| b.report.copied_bytes).sum();
        let held = self
            .backups
            .iter()
            .map(|b| b.report.held_retired_bytes)
            .max()
            .unwrap_or(0);
        let _ = writeln!(
            out,
            "backups: {} — time p50 {:.1} ms, max {:.1} ms; seal hold p50 {:.3} ms, max {:.3} \
             ms; copied {copied} B in all; held retired at most {held} B",
            self.backups.len(),
            ms(d50),
            ms(dmax),
            ms(s50),
            ms(smax)
        );
        for (name, w) in [
            ("with backups", &self.with),
            ("without backups", &self.without),
        ] {
            let _ = writeln!(
                out,
                "window {name}: {:.1} s, {} commits ({} failed), commit() p50 {:.3} ms, p99 \
                 {:.3} ms, max {:.3} ms, {} of 100 ms or more",
                w.length.as_secs_f64(),
                w.commits,
                w.failed,
                ms(w.commit[0]),
                ms(w.commit[1]),
                ms(w.commit[2]),
                w.slow
            );
        }
        let _ = writeln!(
            out,
            "restore: open {:.1} ms, {} rows equal to the source at T",
            ms(self.restore),
            self.restore_rows
        );
        let _ = writeln!(
            out,
            "gate: no commit() of 100 ms or more during the backups: {}; linked bytes: cut \
             (copy-only export)",
            if self.with.slow == 0 { "ok" } else { "MISSED" }
        );
        out
    }
}

/// The engine of the run and of its restore: LSM storage, lock statistics on (the seal's hold).
fn config(executor: Option<Arc<WorkerPool>>) -> rizzdb_txn::EngineConfig {
    rizzdb_txn::EngineConfig {
        lock_stats: true,
        row_storage: RowStorage::Lsm,
        ..engine_config(executor.map(|e| e as Arc<dyn rizzdb_txn::Executor>))
    }
}

/// One writer's commit: a fifth insert, a tenth delete, the rest update `value` (the latency
/// run's mix).
fn write_one(engine: &Engine, rng: &mut ChaCha8Rng, zipf: &Zipf, next_id: &AtomicI64) -> bool {
    let mut tx = engine.begin();
    let kind = rng.random_range(0..10);
    let key = rng.random_range(0..next_id.load(Ordering::Relaxed));
    let done = if kind < 2 {
        let row = gen_row(rng, zipf, next_id.fetch_add(1, Ordering::Relaxed));
        tx.insert(ITEMS, row).map(|_| ())
    } else {
        match tx.get_by_pk(ITEMS, &[Value::Int64(key)]) {
            Ok(Some((rid, _))) if kind < 3 => tx.delete(ITEMS, rid),
            Ok(Some((rid, old))) => {
                let mut values = old.values().to_vec();
                values[2] = Value::Int64(rng.random_range(0..1_000_000));
                tx.update(ITEMS, rid, rizzdb_core::Row::new(values))
            }
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        }
    };
    done.is_ok() && tx.commit().is_ok()
}

/// The commits that started in `[from, to)`.
fn window(samples: &[(Instant, Duration, bool)], from: Instant, to: Instant) -> WindowLine {
    let inside: Vec<_> = samples
        .iter()
        .filter(|(at, _, _)| *at >= from && *at < to)
        .collect();
    let times: Vec<Duration> = inside.iter().map(|(_, d, _)| *d).collect();
    WindowLine {
        length: to - from,
        commits: inside.len(),
        failed: inside.iter().filter(|(_, _, ok)| !ok).count(),
        commit: [
            percentile(&times, 50.0),
            percentile(&times, 99.0),
            times.iter().max().copied().unwrap_or_default(),
        ],
        slow: times
            .iter()
            .filter(|d| **d >= Duration::from_millis(100))
            .count(),
    }
}

/// Runs the measurement with the database in `dir` and the backups in `dest/backup-<i>` (both
/// must be empty or absent). Keeps the last backup and removes the others at the end.
///
/// # Panics
///
/// On engine or I/O errors, if the restore does not recover to `T`, or if its rows differ from
/// the source's at `T`.
pub fn backup_bench(dir: &Path, dest: &Path, opts: &BackupBenchOpts) -> BackupBenchReport {
    assert!(opts.backups > 0, "--backups must be positive");
    let mut report = BackupBenchReport::default();
    let executor = WorkerPool::new(2);
    let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir).expect("dir"));
    let engine = Engine::create(vfs, config(Some(executor.clone())))
        .expect("create (the directory must be empty)");
    let t0 = Instant::now();
    setup_reps(&engine, opts.rows, opts.seed, Representations::IndexOnly);
    engine.settle(SETTLE).expect("the engine settles");
    engine.checkpoint().expect("checkpoint after the load");
    report.load = t0.elapsed();
    let done = AtomicBool::new(false);
    let samples: Mutex<Vec<(Instant, Duration, bool)>> = Mutex::new(Vec::new());
    let sample_cv = Condvar::new();
    let next_id = AtomicI64::new(opts.rows);
    let zipf = Zipf::default();
    let target = |i: usize| dest.join(format!("backup-{i}"));
    let mut source_rows = Vec::new();
    let mut backup_ts = rizzdb_core::Timestamp::ZERO;
    let (mut with, mut without) = (Instant::now(), Instant::now());
    let mut without_end = without;
    std::thread::scope(|scope| {
        for w in 0..2u64 {
            let (engine, done, samples, sample_cv, next_id, zipf) =
                (&engine, &done, &samples, &sample_cv, &next_id, &zipf);
            let seed = opts.seed;
            let interval = Duration::from_secs_f64(2.0 / opts.commit_rate);
            scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed * 10 + w);
                let mut intended = Instant::now();
                while !done.load(Ordering::Acquire) {
                    intended += interval;
                    if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    let t = Instant::now();
                    let ok = write_one(engine, &mut rng, zipf, next_id);
                    samples.lock().expect("samples").push((t, t.elapsed(), ok));
                    sample_cv.notify_all();
                }
            });
        }
        let wait_window_commits = |from: Instant, min_commits: usize| {
            if min_commits == 0 {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut guard = samples.lock().expect("samples");
            while guard.iter().filter(|(at, _, _)| *at >= from).count() < min_commits {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    panic!("writers did not record {min_commits} commit(s) within 30 s");
                };
                let (g, _) = sample_cv.wait_timeout(guard, rem).expect("sample_cv");
                guard = g;
            }
        };
        // The writers' warm-up is not measured.
        if !opts.warmup.is_zero() {
            std::thread::sleep(opts.warmup);
        }
        with = Instant::now();
        let mut pin = None;
        for i in 0..opts.backups {
            if i + 1 == opts.backups {
                // Ensure concurrent commits land inside the backups window before the final backup
                // seals when event-synchronized mode is requested.
                wait_window_commits(with, opts.min_window_commits);
                pin = Some(engine.begin_read_only());
            }
            let dest_vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(target(i)).expect("dest"));
            engine.take_anatomy_window();
            let t = Instant::now();
            let r = engine
                .backup(dest_vfs, BackupOptions::default())
                .expect("backup");
            let duration = t.elapsed();
            let seal_hold = engine.take_anatomy_window().kind_max
                [rizzdb_txn::anatomy::SectionKind::Seal as usize];
            report.backups.push(BackupLine {
                duration,
                seal_hold,
                report: r,
            });
        }
        let length = with.elapsed();
        let r = &report.backups[opts.backups - 1].report;
        backup_ts = r.backup_ts;
        assert!(engine.horizon() <= backup_ts, "the pin keeps T readable");
        source_rows = engine
            .read_at(backup_ts)
            .expect("read at T")
            .scan(ITEMS)
            .expect("scan at T");
        drop(pin);
        report.with = WindowLine {
            length,
            ..WindowLine::default()
        };
        without = Instant::now();
        std::thread::sleep(length);
        wait_window_commits(without, opts.min_window_commits);
        without_end = if opts.min_window_commits > 0 {
            Instant::now()
        } else {
            without + length
        };
        done.store(true, Ordering::Release);
    });
    {
        let samples = samples.lock().expect("samples");
        report.with = window(&samples, with, with + report.with.length);
        report.without = window(&samples, without, without_end);
    }
    drop(engine);
    assert!(
        executor.panics().is_empty(),
        "maintenance panicked: {:?}",
        executor.panics()
    );
    let last = target(opts.backups - 1);
    let t = Instant::now();
    let restored = Engine::open(
        Arc::new(StdVfs::new(&last).expect("restore dir")),
        config(None),
    )
    .expect("restore");
    report.restore = t.elapsed();
    assert_eq!(restored.visible_ts(), backup_ts, "the restore recovers T");
    let rows = restored.begin_read_only().scan(ITEMS).expect("scan");
    assert!(
        rows == source_rows,
        "the restore's rows equal the source's at T"
    );
    report.restore_rows = rows.len();
    drop(restored);
    for i in 0..opts.backups - 1 {
        let _ = std::fs::remove_dir_all(target(i));
    }
    report
}
