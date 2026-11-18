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
//! With `representations` (Phase 14 exit criterion 6) the projection `big_p (k, ver)` and the
//! index `big_ver (ver)` are created after the load (a sampled build stage), a third reader
//! issues forced projection range scans and forced index lookups checked against the digest,
//! the reopen must load both (no build across the open), and the verification checks both
//! completely; the ceiling is `budget + 96 MiB` and every sample records
//! `Engine::representation_bytes`.
//!
//! With `storage` `Column` (Phase 15 exit criterion 4) the table is column-primary: a fourth
//! reader runs columnar scans of `(k, ver)` with a filter `k` in a range of 100 (a filter, not
//! a seek: each scan merges the whole table), the next starting one second after the previous
//! ended, each checked against the digest like the key-range reader; the verification also
//! scans `(k, ver)` columnarly with filters of 65 536-key ranges.
//!
//! With `ordered` (Phase 23 exit 7) the ordered index `big_ver_k (ver, k)` is built by backfill
//! after the load (in the build stage, with the representations if both are on), an index
//! reader issues ordered-index range reads (`ver = v`, `k` in a range of 100) checked against
//! the digest, the reopen finds the index ready (its tree is the table's authority: no build),
//! and the verification walks the whole index in pages of 65 536 entries: every entry's
//! `(ver, k)` equals its key's present digest state and its `RowId` the key's row's, and the
//! entries count the present keys.
//! The ceiling is `budget + 96 MiB` (the build's sort buffer is counted, decision 15).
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

use nexdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, ProjectionId, Row, TableDefInput, TableId, Value,
    ValueRange,
};
use nexdb_log::StdVfs;
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, ThreadExecutor};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const T: TableId = TableId::ZERO;
const DELETED: u64 = 1 << 63;
const PREV_DELETED: u64 = 1 << 62;
const VERSION: u64 = (1 << 62) - 1;

/// Sampled stages, the index into the per-stage maxima.
const LOAD: usize = 0;
const BUILD: usize = 1;
const WORKLOAD: usize = 2;
const REOPEN: usize = 3;
const VERIFY: usize = 4;
/// Keys per projection range of the verification (Phase 14 test plan).
const VERIFY_RANGE: u64 = 65_536;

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
    /// Phase 14: create the projection `big_p (k, ver)` and the index `big_ver (ver)` after the
    /// load, run the third reader and verify both (ceiling `budget + 96 MiB`).
    pub representations: bool,
    /// The table's storage: `Lsm` (Phase 13b) or `Column` (Phase 15: the fourth reader and the
    /// columnar verification).
    pub storage: RowStorage,
    /// Phase 23: build the ordered index `big_ver_k (ver, k)` after the load, run the index
    /// reader and verify the whole index (ceiling `budget + 96 MiB`).
    pub ordered: bool,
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
    /// On disk after the load (code review of items 2a, 2b and 8, L3; `load.1` is the
    /// authority's `live_bytes`, the encoded rows the criterion counts): bytes of the runs the
    /// published `Version` names, of every `.run` file, and of the WAL segments.
    pub load_disk: (u64, u64, u64),
    /// Live bytes at the end of the workload, keys ever used.
    pub end: (u64, u64),
    /// At the end of the workload: bytes of the runs the published `Version` names (both
    /// trees), and bytes of every `.run` file in the directory (including retired runs that the
    /// next checkpoint's cleanup deletes).
    pub run_bytes: (u64, u64),
    /// The highest 1-second sample in the load, the build (Phase 14; 0 without
    /// representations), the workload, the reopen (sampled every 10 ms) and the verification.
    pub heap_max: [u64; 5],
    /// The heap ceiling: `budget + 64 MiB`, `budget + 96 MiB` with representations.
    pub ceiling: u64,
    /// The highest `Engine::representation_bytes().total()` of each stage's samples (as
    /// `heap_max`; the reopen has no engine to ask until `open` returns).
    pub rep_bytes_max: [u64; 5],
    /// The build stage: time until both representations cover the load and a checkpoint
    /// persisted them.
    pub build: Duration,
    /// The block cache's bytes before and after the build stage (the builds' full scans fill
    /// it; part of `memory_budget`, not of the representations).
    pub build_cache: (u64, u64),
    /// The third reader: forced projection range scans, forced index lookups, rows checked.
    pub third_reader: [u64; 3],
    /// Phase 15, column tables: the fourth reader's scans, rows checked, scan duration p50 /
    /// p99 / p99.9 / max, and block bytes read per scan (mean; `LsmStats::column_bytes_read`).
    pub fourth_reader: (u64, u64, [Duration; 4], u64),
    /// Phase 15, column tables: the columnar verification's rows checked and time.
    pub verified_columns: (u64, Duration),
    /// The reopen with representations: loaded at open, builds when `open` returned
    /// (`ProjectionStats::builds + IndexStats::builds`; a handover rebuild starts after open, so
    /// the assertion that none ran is `verified_reps.3`, read after the verification), rebuilt
    /// with reasons.
    pub reopen_loaded: (usize, usize, Vec<String>),
    /// The verification of the representations: projection rows checked in ranges of 65 536
    /// keys, index values and their rows compared exactly, builds at the end, time.
    pub verified_reps: (u64, u64, u64, usize, Duration),
    /// Phase 23, the ordered index: its build (backfill to `IndexReady`) time, the index
    /// reader's range reads and rows checked, and the verification's entries checked and time.
    pub ordered: (Duration, [u64; 2], u64, Duration),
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
        primary_key: vec![ColumnId::ZERO],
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

    /// The states of keys `key..key + n` (one read; slots past the end read 0).
    fn states(&self, key: u64, n: u64) -> Vec<u64> {
        let mut b = vec![0u8; usize::try_from(n * 16).expect("fits")];
        let mut read = 0;
        while read < b.len() {
            let got = self
                .0
                .read_at(&mut b[read..], key * 16 + read as u64)
                .expect("digest read");
            if got == 0 {
                break;
            }
            read += got;
        }
        b.as_chunks::<16>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(c[..8].try_into().expect("8")))
            .collect()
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

/// Checks a row read for `key` between digest states `d1` (read before the snapshot was taken)
/// and `d2` (after the read). Each key has one writer with at most one commit in flight, and a
/// writer stores the new state before it commits, so the snapshot sees the state of version
/// `ver(d1) − 1` (if `d1`'s commit was in flight), `ver(d1)`, any state between, or `ver(d2)`.
///
/// Absence is allowed only if one of those states is absent (code review of items 2a, 2b and
/// 8, M3): `d1` or `d2` is absent, the state before `d1` was (`PREV_DELETED` of `d1`, or of
/// `d2` when it directly follows `d1`), or a state between them is unknown (`ver(d2) >
/// ver(d1) + 1`). A present row's version lies in `[ver(d1) − 1, ver(d2)]` and its content
/// is the row of that version.
fn check_read(key: u64, d1: u64, d2: u64, row: Option<&Row>) -> Result<(), String> {
    match row {
        None => check_absent(key, d1, d2),
        Some(row) => check_row(key, (d1 & VERSION).saturating_sub(1), d2, row),
    }
}

fn check_absent(key: u64, d1: u64, d2: u64) -> Result<(), String> {
    let (v1, v2) = (d1 & VERSION, d2 & VERSION);
    let absent_ok = !present(d1)
        || !present(d2)
        || d1 & PREV_DELETED != 0
        || (v2 == v1 + 1 && d2 & PREV_DELETED != 0)
        || v2 > v1 + 1;
    if absent_ok {
        Ok(())
    } else {
        Err(format!("key {key} absent, digest {d1:#x}..{d2:#x}"))
    }
}

/// [`check_read`] for a read that returns only the version (`ver` of a projection row): the
/// same absence rule and version bounds, no content.
fn check_version(key: u64, d1: u64, d2: u64, version: Option<u64>) -> Result<(), String> {
    match version {
        None => check_absent(key, d1, d2),
        Some(v) => {
            let lo = (d1 & VERSION).saturating_sub(1);
            if v < lo || v > d2 & VERSION {
                Err(format!(
                    "key {key} version {v}, expected {lo}..={}",
                    d2 & VERSION
                ))
            } else {
                Ok(())
            }
        }
    }
}

fn int(v: &Value) -> u64 {
    let Value::Int64(i) = v else {
        panic!("Int64 expected, got {v:?}")
    };
    u64::try_from(*i).expect("non-negative")
}

/// The `(k, ver)` rows of a forced projection scan over keys `lo..hi`, sorted by key (a
/// projection returns `RowId` order; a re-inserted key has a newer `RowId`).
fn projection_range(tx: &nexdb_txn::Txn<'_>, p: ProjectionId, lo: u64, hi: u64) -> Vec<(u64, u64)> {
    let range = ValueRange {
        column: ColumnId::ZERO,
        lower: std::ops::Bound::Included(Value::Int64(i64::try_from(lo).expect("k"))),
        upper: std::ops::Bound::Excluded(Value::Int64(i64::try_from(hi).expect("k"))),
    };
    let batch = tx
        .scan_projection(p, Some(&range))
        .expect("projection scan");
    sorted_pairs(&batch, lo, hi, "projection")
}

/// Phase 15: the `(k, ver)` rows of a columnar table scan with the filter `k` in `lo..hi`,
/// sorted by key.
fn columns_range(tx: &nexdb_txn::Txn<'_>, lo: u64, hi: u64) -> Vec<(u64, u64)> {
    let range = ValueRange {
        column: ColumnId::ZERO,
        lower: std::ops::Bound::Included(Value::Int64(i64::try_from(lo).expect("k"))),
        upper: std::ops::Bound::Excluded(Value::Int64(i64::try_from(hi).expect("k"))),
    };
    let batch = tx
        .scan_table_columns(T, &[ColumnId::ZERO, ColumnId::new(1)], Some(&range))
        .expect("table-columns scan");
    sorted_pairs(&batch, lo, hi, "table-columns scan")
}

/// The `(k, ver)` pairs of a two-column batch, sorted by key, each key once, inside `lo..hi`.
fn sorted_pairs(batch: &nexdb_core::Batch, lo: u64, hi: u64, what: &str) -> Vec<(u64, u64)> {
    let (nexdb_core::ColumnVec::Int64(ks), nexdb_core::ColumnVec::Int64(vs)) =
        (&batch.columns[0].data, &batch.columns[1].data)
    else {
        panic!("(k, ver) are Int64")
    };
    let mut rows: Vec<(u64, u64)> = ks
        .iter()
        .zip(vs)
        .map(|(k, v)| {
            (
                u64::try_from(*k).expect("k"),
                u64::try_from(*v).expect("ver"),
            )
        })
        .collect();
    rows.sort_unstable();
    for w in rows.windows(2) {
        assert!(w[0].0 < w[1].0, "key {} twice in the {what}", w[0].0);
    }
    if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
        assert!(
            first.0 >= lo && last.0 < hi,
            "{what} rows outside {lo}..{hi}"
        );
    }
    rows
}

/// Each key of `lo..hi` with its version in `rows` (sorted by key, inside the range, as
/// [`sorted_pairs`] returns them), `None` for a key `rows` does not hold.
fn versions_in(rows: &[(u64, u64)], lo: u64, hi: u64) -> impl Iterator<Item = (u64, Option<u64>)> {
    let mut found = rows.iter().peekable();
    (lo..hi).map(move |k| match found.peek() {
        Some((rk, v)) if *rk == k => {
            found.next();
            (k, Some(*v))
        }
        _ => (k, None),
    })
}

/// Checks a present row of `key`: its content is the row of its version, and the version is
/// at least `lo` and at most `ver(d2)`.
fn check_row(key: u64, lo: u64, d2: u64, row: &Row) -> Result<(), String> {
    let Value::Int64(v) = row.values()[1] else {
        return Err(format!("key {key}: version column {:?}", row.values()[1]));
    };
    let v = u64::try_from(v).map_err(|e| e.to_string())?;
    if *row != row_of(key, v) {
        return Err(format!("key {key} version {v}: content differs"));
    }
    if v < lo || v > d2 & VERSION {
        return Err(format!(
            "key {key} version {v}, expected {lo}..={}",
            d2 & VERSION
        ));
    }
    Ok(())
}

fn key_of(row: &Row) -> u64 {
    let Value::Int64(k) = row.values()[0] else {
        panic!("key column {:?}", row.values()[0])
    };
    u64::try_from(k).expect("key")
}

fn config(opts: &LtmOptions, executor: Option<Arc<ThreadExecutor>>) -> EngineConfig {
    EngineConfig {
        row_storage: opts.storage,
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
    max: [AtomicU64; 5],
    rep_max: [AtomicU64; 5],
    stage: AtomicU64,
    violations: AtomicU64,
    samples: AtomicU64,
    metadata_max: AtomicU64,
}

impl Sampler<'_> {
    fn sample(&self, metadata: Option<u64>, reps: Option<u64>) {
        let heap = u64::try_from((self.live)() - self.base).unwrap_or(0);
        let stage = usize::try_from(self.stage.load(Ordering::Relaxed)).expect("stage");
        self.max[stage].fetch_max(heap, Ordering::Relaxed);
        if let Some(r) = reps {
            self.rep_max[stage].fetch_max(r, Ordering::Relaxed);
        }
        if stage == BUILD {
            println!(
                "build sample: heap {} KiB, representations {} KiB",
                heap >> 10,
                reps.unwrap_or(0) >> 10
            );
        }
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

/// The third reader's forced projection range scan: `(k, ver)` for 100 keys from a random
/// used key, each key checked against its digest states before and after the snapshot (the
/// key-range rule of the second reader, by version).
fn third_reader_range(
    engine: &Engine,
    digest: &Digest,
    p: ProjectionId,
    rng: &mut ChaCha8Rng,
    next_key: &AtomicU64,
    counters: &[AtomicU64; 12],
) {
    let used = next_key.load(Ordering::Relaxed).max(1);
    let key = rng.random_range(0..used);
    let d1s = digest.states(key, 100);
    let tx = engine.begin_read_only();
    let rows = projection_range(&tx, p, key, key + 100);
    let d2s = digest.states(key, 100);
    for (i, (k, version)) in versions_in(&rows, key, key + 100).enumerate() {
        check_version(k, d1s[i], d2s[i], version).expect("forced projection range row");
    }
    counters[9].fetch_add(1, Ordering::Relaxed);
    counters[11].fetch_add(rows.len() as u64, Ordering::Relaxed);
}

/// Phase 15: one scan of the fourth reader: a columnar scan of `(k, ver)` filtered to the 100
/// keys from a random used key (the filter does not seek: the scan merges the whole table),
/// each key checked against its digest states before and after the snapshot. Returns the rows,
/// the scan's duration and the block bytes it read (the counter is the engine's; only this
/// reader scans columnarly during the workload).
fn fourth_reader_scan(
    engine: &Engine,
    digest: &Digest,
    rng: &mut ChaCha8Rng,
    next_key: &AtomicU64,
) -> (u64, Duration, u64) {
    let used = next_key.load(Ordering::Relaxed).max(1);
    let key = rng.random_range(0..used);
    let d1s = digest.states(key, 100);
    let bytes0 = engine.lsm_stats().column_bytes_read;
    let started = Instant::now();
    let tx = engine.begin_read_only();
    let rows = columns_range(&tx, key, key + 100);
    drop(tx);
    let took = started.elapsed();
    let bytes = engine.lsm_stats().column_bytes_read - bytes0;
    let d2s = digest.states(key, 100);
    for (i, (k, version)) in versions_in(&rows, key, key + 100).enumerate() {
        check_version(k, d1s[i], d2s[i], version).expect("table-columns scan row");
    }
    (rows.len() as u64, took, bytes)
}

/// Phase 15: the columnar verification (no writers): `(k, ver)` scanned columnarly with filters
/// of 65 536-key ranges, each key's presence and version equal to its digest slot. Returns the
/// rows.
fn verify_columns(engine: &Engine, digest: &Digest, keys: u64) -> u64 {
    let mut rows_checked = 0;
    let mut lo = 0;
    while lo < keys {
        let hi = (lo + VERIFY_RANGE).min(keys);
        let tx = engine.begin_read_only();
        let rows = columns_range(&tx, lo, hi);
        drop(tx);
        let states = digest.states(lo, hi - lo);
        for ((k, row), d) in versions_in(&rows, lo, hi).zip(states) {
            let expected = present(d).then_some(d & VERSION);
            assert_eq!(row, expected, "table-columns scan: key {k} (digest {d:#x})");
        }
        rows_checked += rows.len() as u64;
        lo = hi;
    }
    rows_checked
}

/// The third reader's forced index lookup `ver = v`: a first lookup names the keys, their
/// digest states are read, a second snapshot looks up again; each of its rows has version `v`,
/// the content of `(k, v)` and the version bounds of its key (only the upper bound for a key
/// the first lookup did not name), and a key the first lookup found at `v` whose digest did
/// not change since must be found again.
fn third_reader_lookup(
    engine: &Engine,
    digest: &Digest,
    i: IndexId,
    v: u64,
    counters: &[AtomicU64; 12],
) {
    let value = Value::Int64(i64::try_from(v).expect("v"));
    let first = engine
        .begin_read_only()
        .index_lookup(i, &value)
        .expect("forced index lookup");
    let before: std::collections::HashMap<u64, u64> = first
        .iter()
        .map(|(_, r)| {
            let k = key_of(r);
            (k, digest.get(k).0)
        })
        .collect();
    let tx = engine.begin_read_only();
    let rows = tx.index_lookup(i, &value).expect("forced index lookup");
    drop(tx);
    let mut seen = std::collections::HashSet::new();
    for (_, row) in &rows {
        let k = key_of(row);
        assert!(seen.insert(k), "key {k} twice in the lookup of ver = {v}");
        assert_eq!(int(&row.values()[1]), v, "key {k}: the lookup of ver = {v}");
        let d2 = digest.get(k).0;
        let lo = before
            .get(&k)
            .map_or(0, |d1| (d1 & VERSION).saturating_sub(1));
        check_row(k, lo, d2, row).expect("forced index lookup row");
    }
    for (k, d1) in &before {
        if present(*d1) && *d1 & VERSION == v && digest.get(*k).0 == *d1 {
            assert!(
                seen.contains(k),
                "key {k} at ver = {v} missing from the lookup"
            );
        }
    }
    counters[10].fetch_add(1, Ordering::Relaxed);
    counters[11].fetch_add(rows.len() as u64, Ordering::Relaxed);
}

/// The verification of the representations (no writers): the projection scanned in ranges of
/// 65 536 keys, each key's presence and version equal to its digest slot; every index value's
/// keys (a forced index scan of `k`) equal, as a set, to the digest's present keys at that
/// version, and the facet counts equal to the digest's. Returns the projection rows, the index
/// values and the index rows.
fn verify_representations(
    engine: &Engine,
    digest: &Digest,
    p: ProjectionId,
    i: IndexId,
    keys: u64,
) -> (u64, u64, u64) {
    let mut per_version: std::collections::BTreeMap<u64, u64> = Default::default();
    let mut projection_rows = 0;
    let mut lo = 0;
    while lo < keys {
        let hi = (lo + VERIFY_RANGE).min(keys);
        let tx = engine.begin_read_only();
        let rows = projection_range(&tx, p, lo, hi);
        drop(tx);
        let states = digest.states(lo, hi - lo);
        for ((k, row), d) in versions_in(&rows, lo, hi).zip(states) {
            let expected = present(d).then_some(d & VERSION);
            assert_eq!(row, expected, "projection: key {k} (digest {d:#x})");
            if let Some(v) = expected {
                *per_version.entry(v).or_default() += 1;
            }
        }
        projection_rows += rows.len() as u64;
        lo = hi;
    }
    let tx = engine.begin_read_only();
    let facets: std::collections::BTreeMap<u64, u64> = tx
        .facet_counts(i)
        .expect("facet counts")
        .iter()
        .map(|(v, n)| (int(v), *n as u64))
        .collect();
    assert_eq!(facets, per_version, "index facet counts = the digest's");
    let mut index_rows = 0;
    for &v in per_version.keys() {
        let batch = tx
            .index_scan(
                i,
                &Value::Int64(i64::try_from(v).expect("v")),
                &[ColumnId::ZERO],
            )
            .expect("forced index scan");
        // The key column read directly: `Batch::rows` would allocate a row per key (about
        // 60 MiB for the ~860 000 rows at version 1).
        let nexdb_core::ColumnVec::Int64(column) = &batch.columns[0].data else {
            panic!("k is Int64")
        };
        let mut ks: Vec<u64> = column
            .iter()
            .map(|k| u64::try_from(*k).expect("k"))
            .collect();
        drop(batch);
        ks.sort_unstable();
        let mut at = 0;
        let mut lo = 0;
        while lo < keys {
            let n = VERIFY_RANGE.min(keys - lo);
            for (k, d) in (lo..lo + n).zip(digest.states(lo, n)) {
                if present(d) && d & VERSION == v {
                    assert_eq!(ks.get(at), Some(&k), "index value {v}: key {k}");
                    at += 1;
                }
            }
            lo += n;
        }
        assert_eq!(
            at,
            ks.len(),
            "index value {v}: keys the digest does not hold"
        );
        index_rows += ks.len() as u64;
    }
    (projection_rows, per_version.len() as u64, index_rows)
}

/// The ordered index's columns `(ver, k)` as `KeyRange::index` takes them.
fn ordered_columns() -> [nexdb_core::IndexColumn; 2] {
    let col = |data_type| nexdb_core::IndexColumn {
        data_type,
        nullable: false,
    };
    [col(DataType::Int64), col(DataType::Int64)]
}

/// The entries `(ver = v, k in lo..hi)` of the ordered index `big_ver_k`.
fn ordered_range(v: u64, lo: u64, hi: u64) -> nexdb_core::KeyRange {
    let int = |x: u64| Value::Int64(i64::try_from(x).expect("fits"));
    nexdb_core::KeyRange::index(
        &ordered_columns(),
        &[int(v)],
        std::ops::Bound::Included(&int(lo)),
        std::ops::Bound::Excluded(&int(hi)),
    )
    .expect("index range")
}

/// Phase 23, the index reader: the rows of `ver = v` and `k` in a range of 100 keys from a
/// random key, read through the ordered index (`Txn::index_range`) twice. The second read lies
/// between two reads of the keys' digest states: each of its rows is in key order, has version
/// `v`, the content of `(k, v)` and its key's version bounds. A key the first read found at
/// `v` whose digest state did not change since must be found again (a writer stores the new
/// state before it commits, so an unchanged state means no newer commit). Returns the rows
/// checked.
fn ordered_reader_range(
    engine: &Engine,
    digest: &Digest,
    o: IndexId,
    v: u64,
    rng: &mut ChaCha8Rng,
    next_key: &AtomicU64,
) -> u64 {
    let used = next_key.load(Ordering::Relaxed).max(1);
    let key = rng.random_range(0..used);
    let range = ordered_range(v, key, key + 100);
    let first = engine
        .begin_read_only()
        .index_range(o, &range, None)
        .expect("ordered-index range");
    let before: Vec<(u64, u64)> = first
        .iter()
        .map(|(_, r)| {
            let k = key_of(r);
            (k, digest.get(k).0)
        })
        .collect();
    drop(first);
    let d1s = digest.states(key, 100);
    let tx = engine.begin_read_only();
    let rows = tx
        .index_range(o, &range, None)
        .expect("ordered-index range");
    drop(tx);
    let d2s = digest.states(key, 100);
    let mut found = rows.iter().map(|(_, r)| (key_of(r), r)).peekable();
    let mut seen = std::collections::HashSet::new();
    let mut last = None;
    for (i, k) in (key..key + 100).enumerate() {
        let row = match found.peek() {
            Some((rk, _)) if *rk == k => found.next().map(|(_, r)| r),
            _ => None,
        };
        if let Some(row) = row {
            assert!(last < Some(k), "ordered-index range: key order");
            last = Some(k);
            seen.insert(k);
            assert_eq!(int(&row.values()[1]), v, "key {k}: the range of ver = {v}");
            check_row(k, (d1s[i] & VERSION).saturating_sub(1), d2s[i], row)
                .expect("ordered-index range row");
        }
    }
    assert!(
        found.next().is_none(),
        "ordered-index rows outside the range or out of order"
    );
    for (k, d) in before {
        if present(d) && d & VERSION == v && digest.get(k).0 == d {
            assert!(
                seen.contains(&k),
                "key {k} at ver = {v} missing from the ordered-index range"
            );
        }
    }
    rows.len() as u64
}

/// Phase 23, the verification of the ordered index (no writers): the whole index
/// (`KeyRange::all`) read in pages of 65 536 entries through `Txn::index_entries`, each page
/// starting after the last entry of the one before. `index_entries` returns the entries
/// visible at the snapshot (a stale entry, whose row no longer holds its tuple, is not
/// returned; Phase 24 item 1, Phase 23 review L2), so the pages hold one entry per present
/// key. Every entry `(ver, k)` must be
/// its key's present digest state, and its `RowId` the key's row's (a point read by key); the
/// entries are in index order and their count is returned (the caller compares it with the
/// present keys; review of items 12–13).
fn verify_ordered(engine: &Engine, digest: &Digest, o: IndexId) -> u64 {
    let cols = ordered_columns();
    let mut entries = 0;
    let mut lower = std::ops::Bound::Unbounded;
    let mut last: Option<(u64, u64)> = None;
    loop {
        let range = nexdb_core::KeyRange {
            lower: lower.clone(),
            upper: std::ops::Bound::Unbounded,
        };
        let tx = engine.begin_read_only();
        let page = tx
            .index_entries(
                o,
                &range,
                Some(usize::try_from(VERIFY_RANGE).expect("fits")),
            )
            .expect("ordered-index entries");
        for (tuple, id) in &page {
            let (v, k) = (int(&tuple[0]), int(&tuple[1]));
            assert!(
                last < Some((v, k)),
                "ordered index: entry order at ({v}, {k})"
            );
            last = Some((v, k));
            let d = digest.get(k).0;
            assert!(
                present(d) && d & VERSION == v,
                "ordered index: entry (ver {v}, key {k}), digest {d:#x}"
            );
            let (rid, _) = tx
                .get_by_pk(T, &[Value::Int64(i64::try_from(k).expect("k"))])
                .expect("verify read")
                .expect("present");
            assert_eq!(*id, rid, "ordered index: the RowId of key {k}");
        }
        drop(tx);
        entries += page.len() as u64;
        match page.last() {
            Some((tuple, id)) if page.len() as u64 == VERIFY_RANGE => {
                let key = nexdb_core::Key::encode_index(&cols, tuple, *id).expect("an entry");
                lower = std::ops::Bound::Excluded(key);
            }
            _ => break,
        }
    }
    entries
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
        ceiling: opts.budget
            + if opts.representations || opts.ordered {
                96 << 20
            } else {
                64 << 20
            },
        max: Default::default(),
        rep_max: Default::default(),
        stage: AtomicU64::new(LOAD as u64),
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
    let reps_of = |e: &Engine| Some(e.representation_bytes().total() as u64);
    let engine_ref = &engine;
    let (sampler_ref, done_ref) = (&sampler, &done);

    // Stage 0: the load (1 000 rows per commit), sampled every second.
    let started = Instant::now();
    std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(metadata(engine_ref), reps_of(engine_ref));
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
    report.load_disk = (
        engine.lsm_status(T).expect("lsm table").run_bytes,
        dir_bytes(&opts.dir, ".run", ""),
        dir_bytes(&opts.dir, "", "wal-"),
    );
    println!("load: {:?}, on disk {:?}", report.load, report.load_disk);

    // Stage 1 (Phase 14): the projection and the index, created after the load so the
    // streaming handover builds run at full size, sampled every second.
    let mut ids = None;
    let mut ordered = None;
    if opts.representations || opts.ordered {
        sampler.stage.store(BUILD as u64, Ordering::Relaxed);
        done.store(false, Ordering::Release);
        let cache_before = engine.lsm_cache_stats().bytes;
        let started = Instant::now();
        ids = std::thread::scope(|s| {
            let _stop = SetOnDrop(&done);
            s.spawn(move || {
                while !done_ref.load(Ordering::Acquire) {
                    sampler_ref.sample(metadata(engine_ref), reps_of(engine_ref));
                    engine_ref.gc();
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
            let wait = Duration::from_secs(1_800);
            // Phase 23: the ordered index's backfill, alone first (its time is reported).
            if opts.ordered {
                let started = Instant::now();
                let (o, _) = engine
                    .create_ordered_index(
                        "big_ver_k",
                        T,
                        vec![ColumnId::new(1), ColumnId::ZERO],
                        false,
                    )
                    .expect("ordered index");
                engine
                    .wait_index_ready(o, wait)
                    .expect("ordered index built");
                ordered = Some((o, started.elapsed()));
            }
            let reps = opts.representations.then(|| {
                let (p, _) = engine
                    .create_projection("big_p", T, vec![ColumnId::ZERO, ColumnId::new(1)])
                    .expect("projection");
                let (i, _) = engine
                    .create_index("big_ver", T, ColumnId::new(1))
                    .expect("index");
                let ts = engine.visible_ts();
                assert!(engine.wait_for_coverage(p, ts, wait), "projection built");
                assert!(engine.wait_for_index(i, ts, wait), "index built");
                (p, i)
            });
            // One checkpoint persists both (a short run's checkpoint task may not run before
            // the reopen, which then would find them "created in the tail").
            engine.checkpoint().expect("checkpoint after the build");
            // One sample with both attached, so the stage records their reported heap
            // (`representation_bytes` counts only attached representations; code review of
            // item 7).
            sampler_ref.sample(metadata(engine_ref), reps_of(engine_ref));
            done.store(true, Ordering::Release);
            reps
        });
        report.build = started.elapsed();
        report.build_cache = (cache_before, engine.lsm_cache_stats().bytes);
        println!(
            "build: {:?}, block cache {:?} bytes before and after",
            report.build, report.build_cache
        );
    }

    // Stage 2: the mixed workload.
    sampler.stage.store(WORKLOAD as u64, Ordering::Relaxed);
    done.store(false, Ordering::Release);
    let lsm0 = engine.lsm_stats();
    let cache0 = engine.lsm_cache_stats();
    let loaded = next_key.load(Ordering::Relaxed);
    let inserts_from = AtomicI64::new(i64::try_from(loaded).expect("keys"));
    let counters: [AtomicU64; 12] = Default::default();
    let max_version = AtomicU64::new(1);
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
                    sampler_ref.sample(metadata(engine_ref), reps_of(engine_ref));
                    last = Instant::now();
                }
            }
        });
        for w in 0..2u64 {
            let (counters, latencies, inserts_from) = (&counters, &latencies, &inserts_from);
            let (next_key, max_version) = (&next_key, &max_version);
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
                    let current = tx.get_by_pk(T, &[Value::Int64(i64::try_from(key).expect("k"))]);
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
                    max_version.fetch_max(version, Ordering::Relaxed);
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
                    // Digest states before the snapshot: the key's, or the range's.
                    let d1 = digest_ref.get(key).0;
                    let d1s = if (6..8).contains(&kind) {
                        digest_ref.states(key, 100)
                    } else {
                        Vec::new()
                    };
                    let tx = engine_ref.begin_read_only();
                    match kind {
                        0..4 => {
                            let got = tx
                                .get_by_pk(T, std::slice::from_ref(&pk))
                                .expect("point read");
                            let d2 = digest_ref.get(key).0;
                            check_read(key, d1, d2, got.as_ref().map(|(_, r)| r))
                                .expect("point read by key");
                            counters[4].fetch_add(1, Ordering::Relaxed);
                        }
                        4..6 => {
                            let got = tx.get_by_pk(T, std::slice::from_ref(&pk)).expect("read");
                            let again = match &got {
                                Some((rid, row)) => {
                                    let again = tx.get(T, *rid).expect("read by RowId");
                                    assert_eq!(again.as_ref(), Some(row), "by RowId = by key");
                                    again
                                }
                                None => None,
                            };
                            let d2 = digest_ref.get(key).0;
                            check_read(key, d1, d2, again.as_ref()).expect("point read by RowId");
                            counters[5].fetch_add(1, Ordering::Relaxed);
                        }
                        6..8 => {
                            let hi = Value::Int64(i64::try_from(key + 100).expect("k"));
                            let range = nexdb_model::history::value_range(
                                &tx.table_def(T).expect("def"),
                                std::ops::Bound::Included(pk.clone()),
                                std::ops::Bound::Excluded(hi),
                            );
                            let rows = tx.scan_range(T, &range).expect("key range");
                            let d2s = digest_ref.states(key, 100);
                            // Every key of the range: present rows in key order with their
                            // digest bounds, absent keys allowed to be absent.
                            let mut found = rows.iter().map(|(_, r)| (key_of(r), r)).peekable();
                            let mut last = None;
                            for (i, k) in (key..key + 100).enumerate() {
                                let row = match found.peek() {
                                    Some((rk, _)) if *rk == k => found.next().map(|(_, r)| r),
                                    _ => None,
                                };
                                if row.is_some() {
                                    assert!(last < Some(k), "key order");
                                    last = Some(k);
                                }
                                check_read(k, d1s[i], d2s[i], row).expect("key range row");
                            }
                            assert!(
                                found.next().is_none(),
                                "rows outside the range or out of order"
                            );
                            counters[6].fetch_add(1, Ordering::Relaxed);
                            counters[8].fetch_add(rows.len() as u64, Ordering::Relaxed);
                        }
                        _ => {
                            if let Some((rid, _)) =
                                tx.get_by_pk(T, std::slice::from_ref(&pk)).expect("read")
                            {
                                // The chunk's keys are known only after a read: a first read
                                // names them, their digest states are read, then a second
                                // snapshot reads the chunk again and is checked against them.
                                let first = tx.scan_chunk(T, Some(rid), 100).expect("chunk");
                                let before: std::collections::HashMap<u64, u64> = first
                                    .rows
                                    .iter()
                                    .map(|(_, _, r)| {
                                        let k = key_of(r);
                                        (k, digest_ref.get(k).0)
                                    })
                                    .collect();
                                let tx2 = engine_ref.begin_read_only();
                                let chunk = tx2.scan_chunk(T, Some(rid), 100).expect("chunk");
                                let mut last = rid;
                                for (id, _, row) in &chunk.rows {
                                    assert!(*id > last, "RowIds strictly increasing after {rid:?}");
                                    last = *id;
                                    let k = key_of(row);
                                    let d2 = digest_ref.get(k).0;
                                    // A key the first read did not name: only the upper bound.
                                    let lo = before
                                        .get(&k)
                                        .map_or(0, |d1| (d1 & VERSION).saturating_sub(1));
                                    check_row(k, lo, d2, row).expect("RowId chunk row");
                                }
                                counters[8].fetch_add(chunk.rows.len() as u64, Ordering::Relaxed);
                            }
                            counters[7].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        if let Some((p, i)) = ids {
            let (counters, next_key, max_version) = (&counters, &next_key, &max_version);
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed * 41);
                while started.elapsed() < opts.workload {
                    if rng.random_bool(0.5) {
                        third_reader_range(engine_ref, digest_ref, p, &mut rng, next_key, counters);
                    } else {
                        let top = max_version.load(Ordering::Relaxed).max(4);
                        let v = rng.random_range(4..=top);
                        third_reader_lookup(engine_ref, digest_ref, i, v, counters);
                    }
                }
            });
        }
        let ordered_reader = ordered.map(|(o, _)| {
            let (next_key, max_version) = (&next_key, &max_version);
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed * 47);
                let mut counts = [0u64; 2];
                while started.elapsed() < opts.workload {
                    let top = max_version.load(Ordering::Relaxed).max(2);
                    let v = rng.random_range(1..=top);
                    counts[1] +=
                        ordered_reader_range(engine_ref, digest_ref, o, v, &mut rng, next_key);
                    counts[0] += 1;
                }
                counts
            })
        });
        let fourth = if opts.storage == RowStorage::Column {
            let next_key = &next_key;
            Some(s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed * 43);
                let (mut rows, mut bytes, mut took) = (0, 0, Vec::new());
                while started.elapsed() < opts.workload {
                    let (r, t, b) = fourth_reader_scan(engine_ref, digest_ref, &mut rng, next_key);
                    rows += r;
                    bytes += b;
                    took.push(t);
                    // The next scan starts one second after this one ended.
                    let left = opts.workload.saturating_sub(started.elapsed());
                    std::thread::sleep(Duration::from_secs(1).min(left));
                }
                (rows, bytes, took)
            }))
        } else {
            None
        };
        while started.elapsed() < opts.workload {
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(reader) = ordered_reader {
            report.ordered.1 = reader.join().expect("ordered-index reader");
        }
        if let Some(fourth) = fourth {
            let (rows, bytes, took) = fourth.join().expect("fourth reader");
            let scans = took.len() as u64;
            report.fourth_reader = (scans, rows, quantiles(took), bytes / scans.max(1));
        }
        // Writers and readers stop by themselves; the sampler when they are done.
        std::thread::sleep(Duration::from_millis(500));
        done.store(true, Ordering::Release);
    });
    let c = |i: usize| counters[i].load(Ordering::Relaxed);
    report.workload = (c(0), [c(1), c(2), c(3)], [c(4), c(5), c(6), c(7)], c(8));
    report.third_reader = [c(9), c(10), c(11)];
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
    println!(
        "workload: {:?}, third reader {:?}, fourth reader {:?}",
        report.workload, report.third_reader, report.fourth_reader
    );

    // Stage 3: drop without a final checkpoint, reopen (replay of the WAL tail), sampled
    // every 10 ms.
    drop(engine);
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
    sampler.stage.store(REOPEN as u64, Ordering::Relaxed);
    let wal_bytes = dir_bytes(&opts.dir, "", "wal-");
    done.store(false, Ordering::Release);
    let executor = ThreadExecutor::new();
    let started = Instant::now();
    let engine = std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(None, None);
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
    let builds = |e: &Engine| {
        e.projection_stats().builds.load(Ordering::Relaxed)
            + e.index_stats().builds.load(Ordering::Relaxed)
    };
    if opts.representations {
        let r = engine.recovery_report();
        report.reopen_loaded = (
            r.derived_loaded.len(),
            builds(&engine),
            r.derived_rebuilt
                .iter()
                .map(|(k, why)| format!("{k:?}: {why}"))
                .collect(),
        );
        println!("reopen with representations: {:?}", report.reopen_loaded);
        assert_eq!(
            (report.reopen_loaded.0, report.reopen_loaded.1),
            (2, 0),
            "the reopen loads both representations and builds none"
        );
    }

    if let Some((o, _)) = ordered {
        // Phase 23: an index tree is the table's authority: ready at open, no build.
        assert!(
            engine.begin_read_only().index_readable(o) && engine.index_build_state(o).is_none(),
            "the reopen finds the ordered index ready"
        );
    }

    // Stage 4: full verification against the digest, and a full `RowId` scan.
    sampler.stage.store(VERIFY as u64, Ordering::Relaxed);
    done.store(false, Ordering::Release);
    let started = Instant::now();
    let keys = report.end.1;
    let engine_ref = &engine;
    let (checked, rows_present, scanned) = std::thread::scope(|s| {
        let _stop = SetOnDrop(&done);
        s.spawn(move || {
            while !done_ref.load(Ordering::Acquire) {
                sampler_ref.sample(metadata(engine_ref), reps_of(engine_ref));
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
                .get_by_pk(T, &[Value::Int64(i64::try_from(key).expect("k"))])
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
        if opts.storage == RowStorage::Column {
            let started = Instant::now();
            let rows = verify_columns(&engine, &digest, keys);
            assert_eq!(
                rows, present_rows,
                "the columnar scans hold every present key"
            );
            report.verified_columns = (rows, started.elapsed());
        }
        if let Some((o, built)) = ordered {
            let started = Instant::now();
            let entries = verify_ordered(&engine, &digest, o);
            report.ordered.0 = built;
            report.ordered.2 = entries;
            report.ordered.3 = started.elapsed();
            assert_eq!(
                entries, present_rows,
                "the ordered index holds every present key"
            );
        }
        if let Some((p, i)) = ids {
            let started = Instant::now();
            let (rows, values, index_rows) = verify_representations(&engine, &digest, p, i, keys);
            report.verified_reps = (rows, values, index_rows, builds(&engine), started.elapsed());
            assert_eq!(
                report.verified_reps.3, 0,
                "no representation was rebuilt after the reopen"
            );
            assert_eq!(rows, present_rows, "the projection holds every present key");
            assert_eq!(
                index_rows, present_rows,
                "the index holds every present key"
            );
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
    report.rep_bytes_max = std::array::from_fn(|i| sampler.rep_max[i].load(Ordering::Relaxed));
    report.ceiling = sampler.ceiling;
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
    /// The reopen's own peak: `heap.1 − heap.0`, the figure comparable with the 4× run's
    /// samples, which also subtract their base (code review of items 2a, 2b and 8, L3).
    pub replay_peak: u64,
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
        let got = tx.get_by_pk(T, &[Value::Int64(i64::try_from(k).expect("k"))]);
        assert_eq!(got.expect("read").map(|(_, r)| r), Some(row_of(k, 1)));
    }
    drop(tx);
    drop(engine);
    OversizedReopen {
        segment_sizes: (written_segment, reopened_segment),
        wal: (replayed, key),
        reopen,
        heap: (base, peak.load(Ordering::Relaxed)),
        replay_peak: peak.load(Ordering::Relaxed) - base,
        ceiling: budget + (64 << 20),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Code review of items 2a, 2b and 8 (M3): absence is accepted only when a state the
    /// snapshot may see is absent; a present row's version lies within the digest bounds.
    #[test]
    fn check_read_accepts_only_states_the_snapshot_may_see() {
        let k = 7;
        // Present at 3 before and after, or 3 then 4 (an update): absence is an error.
        assert!(check_read(k, 3, 3, None).is_err());
        assert!(check_read(k, 3, 4, None).is_err());
        // The state before d1 was deleted (d1's insert may be in flight), d2 deleted, an
        // unknown state between, or never written.
        assert!(check_read(k, 3 | PREV_DELETED, 3 | PREV_DELETED, None).is_ok());
        assert!(check_read(k, 3, 4 | DELETED, None).is_ok());
        assert!(check_read(k, 3, 5, None).is_ok());
        assert!(check_read(k, 0, 0, None).is_ok());
        // Versions 2..=4 are visible between d1 = 3 and d2 = 4.
        for v in 1..=5 {
            let ok = check_read(k, 3, 4, Some(&row_of(k, v))).is_ok();
            assert_eq!(ok, (2..=4).contains(&v), "version {v}");
        }
        assert!(
            check_read(k, 3, 3, Some(&row_of(k + 1, 3))).is_err(),
            "content"
        );
    }
}
