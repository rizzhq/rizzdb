//! The larger-than-memory run (Phase 13b exit criterion 5, item 8): an LSM table on `StdVfs` in
//! a real directory, loaded to at least four times the memory budget of live encoded row data,
//! a mixed workload, a reopen and a full verification, with the live heap sampled every second.
//!
//! Rows are a deterministic function of `(key, version)`, so the expected row of every read is
//! recomputed; the only per-key state is a 16-byte slot per key in a **digest file** outside the
//! database (read and written with `pread`/`pwrite`, never held in memory): the key's version,
//! whether it is deleted, whether the version before it was, and a check value. The run does not
//! use the shadow validator (its state would hold the whole table in memory; spec, test plan).
//!
//! The heap is measured by the caller's counting allocator (`live`), so this runs in the
//! `nexdb-memory` binary, whose global allocator counts; `nexdb-experiment` keeps the system
//! allocator so its latency figures stay comparable with earlier phases.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nexdb_core::{ColumnDef, ColumnId, DataType, KeyRange, Row, TableDefInput, TableId, Value};
use nexdb_log::StdVfs;
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, ThreadExecutor};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const T: TableId = TableId::ZERO;
const DELETED: u64 = 1 << 63;
const PREV_DELETED: u64 = 1 << 62;
const VERSION: u64 = (1 << 62) - 1;

/// Options of the run.
#[derive(Clone, Debug)]
pub struct LtmOptions {
    /// The database directory (created; must be empty or absent).
    pub dir: PathBuf,
    /// `LsmConfig::memory_budget`.
    pub budget: u64,
    /// Live encoded row data to load before the workload (at least 4 × `budget`).
    pub data: u64,
    /// Mixed-workload duration.
    pub workload: Duration,
    /// Commits per second of the two writers together.
    pub commit_rate: f64,
    /// Seed.
    pub seed: u64,
}

/// What the run measured.
#[derive(Debug, Default)]
pub struct LtmReport {
    /// The LSM settings in use.
    pub lsm: String,
    /// WAL segment size in use (capped by the budget).
    pub segment_size: u64,
    /// Rows loaded, live bytes after the load, load time.
    pub load: (u64, u64, Duration),
    /// Live bytes at the end of the workload, keys ever used.
    pub end: (u64, u64),
    /// At the end of the workload: bytes of the runs the published `Version` names (both
    /// trees), and bytes of every `.run` file in the directory (including retired runs that the
    /// next checkpoint's cleanup deletes).
    pub run_bytes: (u64, u64),
    /// Heap ceiling (`budget + 64 MiB`) and the highest 1-second sample in the load, the
    /// workload, the reopen (sampled every 10 ms) and the verification.
    pub heap_max: [u64; 4],
    /// Samples above the ceiling (expected 0), and samples taken.
    pub heap_violations: (u64, u64),
    /// Ceiling of the run metadata (`budget / 4`) and its highest sample.
    pub metadata_max: (u64, u64),
    /// Workload: commits, updates / inserts / deletes, reads checked (point by key, by
    /// `RowId`, key ranges of 100, `RowId` chunks of 100), rows checked in ranges.
    pub workload: (u64, [u64; 3], [u64; 4], u64),
    /// `commit()` p50 / p99 / p99.9 / max during the workload.
    pub commit_latency: [Duration; 4],
    /// Write stalls and stall timeouts during the workload.
    pub stalls: (u64, u64),
    /// Reopen time and the WAL segments it found (bytes of `wal-*` files before the open).
    pub reopen: (Duration, u64),
    /// Full verification: keys checked, rows present, rows counted by a full `RowId` scan,
    /// time.
    pub verified: (u64, u64, u64, Duration),
    /// LSM status at the end of the workload (runs per level, row and key trees).
    pub shape: ([usize; 7], [usize; 7]),
    /// Block cache hit rate during the workload, Bloom false-positive rate.
    pub rates: (f64, f64),
}

fn mix(mut x: u64) -> u64 {
    // splitmix64 finalizer
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn check_value(key: u64, version: u64) -> u64 {
    mix(key.wrapping_mul(0x1000_0000_01B3) ^ version)
}

/// The row of `key` at `version`: `(k, ver, pad)` with a 150–249-byte text pad.
pub fn row_of(key: u64, version: u64) -> Row {
    let mut h = check_value(key, version);
    let len = 150 + (h % 100) as usize;
    let pad: String = (0..len)
        .map(|i| {
            if i % 8 == 0 {
                h = mix(h);
            }
            char::from(b'a' + ((h >> ((i % 8) * 8)) % 26) as u8)
        })
        .collect();
    Row::new(vec![
        Value::Int64(i64::try_from(key).expect("key")),
        Value::Int64(i64::try_from(version).expect("version")),
        Value::Text(pad.into()),
    ])
}

fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: "big".to_owned(),
        columns: vec![
            col("k", DataType::Int64),
            col("ver", DataType::Int64),
            col("pad", DataType::Text),
        ],
        primary_key: ColumnId::ZERO,
    }
}

/// The digest file: 16 bytes per key (`state`, `check`).
struct Digest(File);

impl Digest {
    fn get(&self, key: u64) -> (u64, u64) {
        let mut b = [0u8; 16];
        let n = self.0.read_at(&mut b, key * 16).expect("digest read");
        if n < 16 {
            return (0, 0);
        }
        (
            u64::from_le_bytes(b[..8].try_into().expect("8")),
            u64::from_le_bytes(b[8..].try_into().expect("8")),
        )
    }

    fn set(&self, key: u64, state: u64) {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&state.to_le_bytes());
        b[8..].copy_from_slice(&check_value(key, state & VERSION).to_le_bytes());
        self.0.write_all_at(&b, key * 16).expect("digest write");
    }
}

fn present(state: u64) -> bool {
    state & VERSION != 0 && state & DELETED == 0
}

/// Checks a row read for `key` between digest states `d1` (before the snapshot) and `d2`
/// (after the read). Each key has one writer with at most one commit in flight, and a writer
/// stores the new state before it commits.
fn check_read(key: u64, d1: u64, d2: u64, row: Option<&Row>) -> Result<(), String> {
    match row {
        None => {
            let absent_ok = !present(d1)
                || !present(d2)
                || d1 & PREV_DELETED != 0
                || d1 & VERSION != d2 & VERSION;
            if absent_ok {
                Ok(())
            } else {
                Err(format!("key {key} absent, digest {d1:#x}..{d2:#x}"))
            }
        }
        Some(row) => {
            let Value::Int64(v) = row.values()[1] else {
                return Err(format!("key {key}: version column {:?}", row.values()[1]));
            };
            let v = u64::try_from(v).map_err(|e| e.to_string())?;
            if *row != row_of(key, v) {
                return Err(format!("key {key} version {v}: content differs"));
            }
            let lo = (d1 & VERSION).saturating_sub(1);
            if v < lo || v > d2 & VERSION {
                return Err(format!("key {key} version {v}, digest {d1:#x}..{d2:#x}"));
            }
            Ok(())
        }
    }
}

fn config(opts: &LtmOptions, executor: Option<Arc<ThreadExecutor>>) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig {
            memory_budget: opts.budget,
            ..LsmConfig::standard()
        },
        executor: executor.map(|e| e as Arc<dyn nexdb_txn::Executor>),
        ..EngineConfig::default()
    }
}

/// Samples the live heap and the run metadata.
struct Sampler<'a> {
    live: &'a (dyn Fn() -> i128 + Sync),
    base: i128,
    ceiling: u64,
    max: [AtomicU64; 4],
    stage: AtomicU64,
    violations: AtomicU64,
    samples: AtomicU64,
    metadata_max: AtomicU64,
}

impl Sampler<'_> {
    fn sample(&self, metadata: Option<u64>) {
        let heap = u64::try_from((self.live)() - self.base).unwrap_or(0);
        let stage = usize::try_from(self.stage.load(Ordering::Relaxed)).expect("stage");
        self.max[stage].fetch_max(heap, Ordering::Relaxed);
        self.samples.fetch_add(1, Ordering::Relaxed);
        if heap > self.ceiling {
            self.violations.fetch_add(1, Ordering::Relaxed);
            println!(
                "heap sample above the ceiling: {} MiB (stage {stage})",
                heap >> 20
            );
        }
        if let Some(m) = metadata {
            self.metadata_max.fetch_max(m, Ordering::Relaxed);
        }
    }
}

/// Sets the flag when dropped, so a sampler thread of a scope also stops when the scope's
/// main body panics.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn dir_bytes(dir: &Path, suffix: &str, prefix: &str) -> u64 {
    std::fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.ends_with(suffix) && n.starts_with(prefix)
        })
        .map(|e| e.metadata().map_or(0, |m| m.len()))
        .sum()
}

fn quantiles(mut v: Vec<Duration>) -> [Duration; 4] {
    v.sort_unstable();
    let at = |q: f64| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let i = ((v.len().max(1) - 1) as f64 * q).round() as usize;
        v.get(i).copied().unwrap_or_default()
    };
    [
        at(0.5),
        at(0.99),
        at(0.999),
        v.last().copied().unwrap_or_default(),
    ]
}

/// Runs the larger-than-memory run.
///
/// # Panics
///
/// On engine errors, a read that does not match its digest, or a failed verification.
#[allow(clippy::too_many_lines)]
pub fn larger_than_memory(opts: &LtmOptions, live: &(dyn Fn() -> i128 + Sync)) -> LtmReport {
    assert!(
        !opts.dir.exists() || std::fs::read_dir(&opts.dir).expect("dir").next().is_none(),
        "{} must be empty",
        opts.dir.display()
    );
    let digest_path = opts.dir.with_extension("digest");
    let digest = Digest(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&digest_path)
            .expect("digest file"),
    );
    let mut report = LtmReport::default();
    let sampler = Sampler {
        live,
        base: live(),
        ceiling: opts.budget + (64 << 20),
        max: Default::default(),
        stage: AtomicU64::new(0),
        violations: AtomicU64::new(0),
        samples: AtomicU64::new(0),
        metadata_max: AtomicU64::new(0),
    };
    let executor = ThreadExecutor::new();
    let vfs = Arc::new(StdVfs::new(&opts.dir).expect("dir"));
    let engine = Engine::create(vfs.clone(), config(opts, Some(executor.clone()))).expect("create");
    report.lsm = format!("{:?}", config(opts, None).lsm);
    report.segment_size = engine.wal_segment_size();
    engine.create_table(table()).expect("table");
    let next_key = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let metadata = |e: &Engine| e.lsm_status(T).map(|s| s.metadata_bytes as u64);
    let engine_ref = &engine;
    let (sampler_ref, done_ref) = (&sampler, &done);

    // Stage 0: the load (1 000 rows per commit), sampled every second.
    let started = Instant::now();
    std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(metadata(engine_ref));
                engine_ref.gc();
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        loop {
            let live_bytes = engine.retention().live_bytes;
            if live_bytes >= opts.data {
                break;
            }
            let mut tx = engine.begin();
            for _ in 0..1_000 {
                let k = next_key.fetch_add(1, Ordering::Relaxed);
                tx.insert(T, row_of(k, 1)).expect("insert");
                digest.set(k, 1);
            }
            tx.commit().expect("load commit");
        }
        done.store(true, Ordering::Release);
    });
    report.load = (
        next_key.load(Ordering::Relaxed),
        engine.retention().live_bytes,
        started.elapsed(),
    );
    println!("load: {:?}", report.load);

    // Stage 1: the mixed workload.
    sampler.stage.store(1, Ordering::Relaxed);
    done.store(false, Ordering::Release);
    let lsm0 = engine.lsm_stats();
    let cache0 = engine.lsm_cache_stats();
    let loaded = next_key.load(Ordering::Relaxed);
    let inserts_from = AtomicI64::new(i64::try_from(loaded).expect("keys"));
    let counters: [AtomicU64; 9] = Default::default();
    let latencies = std::sync::Mutex::new(Vec::new());
    let digest_ref = &digest;
    let started = Instant::now();
    std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            let mut last = Instant::now();
            while !done_ref.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                engine_ref.gc();
                if last.elapsed() >= Duration::from_secs(1) {
                    sampler_ref.sample(metadata(engine_ref));
                    last = Instant::now();
                }
            }
        });
        for w in 0..2u64 {
            let (counters, latencies, inserts_from) = (&counters, &latencies, &inserts_from);
            let next_key = &next_key;
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed * 31 + w);
                let interval = Duration::from_secs_f64(2.0 / opts.commit_rate);
                let mut intended = Instant::now();
                let mut lat = Vec::new();
                while started.elapsed() < opts.workload {
                    intended += interval;
                    if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    let kind = rng.random_range(0..100);
                    // Writer w owns the keys k with k % 2 == w.
                    let key = if kind < 15 {
                        loop {
                            let k = u64::try_from(inserts_from.fetch_add(1, Ordering::Relaxed))
                                .expect("key");
                            if k % 2 == w {
                                break k;
                            }
                        }
                    } else {
                        let used = next_key.load(Ordering::Relaxed).max(loaded);
                        rng.random_range(0..used / 2) * 2 + w
                    };
                    let old = digest_ref.get(key).0;
                    let version = (old & VERSION) + 1;
                    let mut tx = engine_ref.begin();
                    let current = tx.get_by_pk(T, &Value::Int64(i64::try_from(key).expect("k")));
                    let current = current.expect("writer read");
                    let prev_deleted = if present(old) { 0 } else { PREV_DELETED };
                    let (state, op) = match current {
                        Some((rid, _)) if (15..30).contains(&kind) => {
                            tx.delete(T, rid).expect("delete");
                            (version | DELETED, 2)
                        }
                        Some((rid, _)) => {
                            tx.update(T, rid, row_of(key, version)).expect("update");
                            (version, 0)
                        }
                        None => {
                            tx.insert(T, row_of(key, version)).expect("insert");
                            (version | prev_deleted, 1)
                        }
                    };
                    digest_ref.set(key, state);
                    let t = Instant::now();
                    tx.commit().expect("workload commit");
                    lat.push(t.elapsed());
                    counters[0].fetch_add(1, Ordering::Relaxed);
                    counters[1 + op].fetch_add(1, Ordering::Relaxed);
                    next_key.fetch_max(key + 1, Ordering::Relaxed);
                }
                latencies.lock().expect("latencies").extend(lat);
            });
        }
        for r in 0..2u64 {
            let counters = &counters;
            let next_key = &next_key;
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed * 37 + r);
                while started.elapsed() < opts.workload {
                    let used = next_key.load(Ordering::Relaxed).max(1);
                    let key = rng.random_range(0..used);
                    let pk = Value::Int64(i64::try_from(key).expect("k"));
                    let kind = rng.random_range(0..10);
                    let d1 = digest_ref.get(key).0;
                    let tx = engine_ref.begin_read_only();
                    match kind {
                        0..4 => {
                            let got = tx.get_by_pk(T, &pk).expect("point read");
                            let d2 = digest_ref.get(key).0;
                            check_read(key, d1, d2, got.as_ref().map(|(_, r)| r))
                                .expect("point read by key");
                            counters[4].fetch_add(1, Ordering::Relaxed);
                        }
                        4..6 => {
                            if let Some((rid, row)) = tx.get_by_pk(T, &pk).expect("read") {
                                let again = tx.get(T, rid).expect("read by RowId");
                                assert_eq!(again.as_ref(), Some(&row), "by RowId = by key");
                                let d2 = digest_ref.get(key).0;
                                check_read(key, d1, d2, again.as_ref())
                                    .expect("point read by RowId");
                            }
                            counters[5].fetch_add(1, Ordering::Relaxed);
                        }
                        6..8 => {
                            let hi = Value::Int64(i64::try_from(key + 100).expect("k"));
                            let range = KeyRange {
                                lower: std::ops::Bound::Included(pk.clone()),
                                upper: std::ops::Bound::Excluded(hi),
                            };
                            let rows = tx.scan_range(T, &range).expect("key range");
                            let mut last = None;
                            for (_, row) in &rows {
                                let Value::Int64(k) = row.values()[0] else {
                                    panic!("key")
                                };
                                let k = u64::try_from(k).expect("k");
                                assert!(last < Some(k) && (key..key + 100).contains(&k));
                                last = Some(k);
                                let Value::Int64(v) = row.values()[1] else {
                                    panic!("ver")
                                };
                                assert_eq!(*row, row_of(k, u64::try_from(v).expect("v")));
                            }
                            counters[6].fetch_add(1, Ordering::Relaxed);
                            counters[8].fetch_add(rows.len() as u64, Ordering::Relaxed);
                        }
                        _ => {
                            if let Some((rid, _)) = tx.get_by_pk(T, &pk).expect("read") {
                                let chunk = tx.scan_chunk(T, Some(rid), 100).expect("chunk");
                                for (id, _, row) in &chunk.rows {
                                    assert!(*id > rid);
                                    let Value::Int64(k) = row.values()[0] else {
                                        panic!()
                                    };
                                    let Value::Int64(v) = row.values()[1] else {
                                        panic!()
                                    };
                                    let (k, v) = (
                                        u64::try_from(k).expect("k"),
                                        u64::try_from(v).expect("v"),
                                    );
                                    assert_eq!(*row, row_of(k, v));
                                }
                                counters[8].fetch_add(chunk.rows.len() as u64, Ordering::Relaxed);
                            }
                            counters[7].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        while started.elapsed() < opts.workload {
            std::thread::sleep(Duration::from_millis(100));
        }
        // Writers and readers stop by themselves; the sampler when they are done.
        std::thread::sleep(Duration::from_millis(500));
        done.store(true, Ordering::Release);
    });
    let c = |i: usize| counters[i].load(Ordering::Relaxed);
    report.workload = (c(0), [c(1), c(2), c(3)], [c(4), c(5), c(6), c(7)], c(8));
    report.commit_latency = quantiles(latencies.into_inner().expect("latencies"));
    let lsm1 = engine.lsm_stats();
    report.stalls = (
        lsm1.stalls - lsm0.stalls,
        lsm1.stall_timeouts - lsm0.stall_timeouts,
    );
    let cache1 = engine.lsm_cache_stats();
    #[allow(clippy::cast_precision_loss)]
    {
        let hits = (cache1.hits - cache0.hits) as f64;
        let misses = (cache1.misses - cache0.misses) as f64;
        report.rates.0 = hits / (hits + misses).max(1.0);
        let neg = (cache1.filter_negatives - cache0.filter_negatives) as f64;
        let fp = (cache1.filter_false_positives - cache0.filter_false_positives) as f64;
        report.rates.1 = fp / (neg + fp).max(1.0);
    }
    let status = engine.lsm_status(T).expect("lsm table");
    report.shape = (status.row_runs, status.key_runs);
    report.end = (
        engine.retention().live_bytes,
        next_key.load(Ordering::Relaxed),
    );
    report.run_bytes = (status.run_bytes, dir_bytes(&opts.dir, ".run", ""));
    println!("workload: {:?}", report.workload);

    // Stage 2: drop without a final checkpoint, reopen (replay of the WAL tail), sampled
    // every 10 ms.
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    sampler.stage.store(2, Ordering::Relaxed);
    let wal_bytes = dir_bytes(&opts.dir, "", "wal-");
    done.store(false, Ordering::Release);
    let executor = ThreadExecutor::new();
    let started = Instant::now();
    let engine = std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(None);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let engine =
            Engine::open(vfs.clone(), config(opts, Some(executor.clone()))).expect("reopen");
        done.store(true, Ordering::Release);
        engine
    });
    report.reopen = (started.elapsed(), wal_bytes);
    println!("reopen: {:?}", report.reopen);

    // Stage 3: full verification against the digest, and a full `RowId` scan.
    sampler.stage.store(3, Ordering::Relaxed);
    done.store(false, Ordering::Release);
    let started = Instant::now();
    let keys = report.end.1;
    let engine_ref = &engine;
    let (checked, rows_present, scanned) = std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(metadata(engine_ref));
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let mut present_rows = 0;
        let mut tx = engine.begin_read_only();
        for key in 0..keys {
            if key % 100_000 == 0 {
                tx = engine.begin_read_only();
            }
            let d = digest.get(key).0;
            let got = tx
                .get_by_pk(T, &Value::Int64(i64::try_from(key).expect("k")))
                .expect("verify read");
            let (_, check) = digest.get(key);
            // A key never used (an insert counter value of the other writer's parity) has an
            // empty slot.
            if d != 0 || check != 0 {
                assert_eq!(check, check_value(key, d & VERSION), "digest slot {key}");
            }
            match got {
                None => assert!(!present(d), "key {key} lost (digest {d:#x})"),
                Some((_, row)) => {
                    assert!(present(d), "key {key} present, digest {d:#x}");
                    assert_eq!(row, row_of(key, d & VERSION), "key {key}");
                    present_rows += 1;
                }
            }
        }
        drop(tx);
        let tx = engine.begin_read_only();
        let mut after = None;
        let mut scanned = 0u64;
        loop {
            let chunk = tx.scan_chunk(T, after, 1_024).expect("scan");
            scanned += chunk.rows.len() as u64;
            match chunk.resume_after {
                None => break,
                some => after = some,
            }
        }
        done.store(true, Ordering::Release);
        (keys, present_rows, scanned)
    });
    assert_eq!(
        rows_present, scanned,
        "a full RowId scan counts the present keys"
    );
    report.verified = (checked, rows_present, scanned, started.elapsed());
    report.heap_max = std::array::from_fn(|i| sampler.max[i].load(Ordering::Relaxed));
    report.heap_violations = (
        sampler.violations.load(Ordering::Relaxed),
        sampler.samples.load(Ordering::Relaxed),
    );
    report.metadata_max = (
        opts.budget / 4,
        sampler.metadata_max.load(Ordering::Relaxed),
    );
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    let _ = std::fs::remove_file(digest_path);
    report
}

/// What [`oversized_reopen`] measured.
#[derive(Debug, Default)]
pub struct OversizedReopen {
    /// Segment size the database was written with, and the one the reopen's budget allows.
    pub segment_sizes: (u64, u64),
    /// WAL bytes replayed (the `wal-*` files before the reopen), rows written.
    pub wal: (u64, u64),
    /// Reopen time.
    pub reopen: Duration,
    /// Live heap before the reopen, and its peak during the reopen (sampled every 10 ms).
    pub heap: (u64, u64),
    /// The 4× run's ceiling at the reopen's budget (`budget + 64 MiB`).
    pub ceiling: u64,
}

/// A reopen whose WAL segments are larger than the budget's cap (Phase 13b exit criterion 8:
/// "reported with its replay heap peak"): an LSM database written with `written_budget`
/// (segments of its cap) and no checkpoint after the table's creation, reopened with `budget`.
///
/// # Panics
///
/// On engine errors.
pub fn oversized_reopen(
    dir: &Path,
    written_budget: u64,
    budget: u64,
    wal_bytes: u64,
    live: &(dyn Fn() -> i128 + Sync),
) -> OversizedReopen {
    assert!(
        !dir.exists() || std::fs::read_dir(dir).expect("dir").next().is_none(),
        "{} must be empty",
        dir.display()
    );
    let config = |b: u64| {
        let lsm = LsmConfig {
            memory_budget: b,
            checkpoint_wal_bytes: u64::MAX,
            ..LsmConfig::standard()
        };
        EngineConfig {
            row_storage: RowStorage::Lsm,
            lsm,
            durable: nexdb_log::DurableConfig {
                segment_size: lsm.segment_cap(),
                ..nexdb_log::DurableConfig::default()
            },
            ..EngineConfig::default()
        }
    };
    let vfs = Arc::new(StdVfs::new(dir).expect("dir"));
    let engine = Engine::create(vfs.clone(), config(written_budget)).expect("create");
    let written_segment = engine.wal_segment_size();
    engine.create_table(table()).expect("table");
    let mut key = 0;
    while dir_bytes(dir, "", "wal-") < wal_bytes {
        let mut tx = engine.begin();
        for _ in 0..1_000 {
            tx.insert(T, row_of(key, 1)).expect("insert");
            key += 1;
        }
        tx.commit().expect("commit");
    }
    drop(engine); // no checkpoint: the reopen replays every segment
    let replayed = dir_bytes(dir, "", "wal-");
    let base = u64::try_from(live()).unwrap_or(0);
    let peak = AtomicU64::new(base);
    let done = AtomicBool::new(false);
    let started = Instant::now();
    let engine = std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(|| {
            while !done.load(Ordering::Acquire) {
                peak.fetch_max(u64::try_from(live()).unwrap_or(0), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Engine::open(vfs.clone(), config(budget)).expect("reopen")
    });
    let reopen = started.elapsed();
    let reopened_segment = engine.wal_segment_size();
    let tx = engine.begin_read_only();
    for k in [0, key / 2, key - 1] {
        let got = tx.get_by_pk(T, &Value::Int64(i64::try_from(k).expect("k")));
        assert_eq!(got.expect("read").map(|(_, r)| r), Some(row_of(k, 1)));
    }
    drop(tx);
    drop(engine);
    OversizedReopen {
        segment_sizes: (written_segment, reopened_segment),
        wal: (replayed, key),
        reopen,
        heap: (base, peak.load(Ordering::Relaxed)),
        ceiling: budget + (64 << 20),
    }
}
