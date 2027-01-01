//! Repeatable embedded OLTP benchmark.
//!
//! Single-threaded embedded workload over `accounts(id INT PRIMARY KEY, balance INT, payload TEXT)`
//! designed for side-by-side comparison with native `libsqlite3` (`scripts/bench/oltp-compare-sqlite.py`).

use std::fmt::Write as _;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::RngExt as _;
use rand::SeedableRng as _;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Key, KeyRange, Row, TableDefInput, Value};
use rizzdb_log::StdVfs;
use rizzdb_query::{SqlResult, prepare_sql};
use rizzdb_txn::{Durability, Engine, EngineConfig, RowStorage};

/// Parameters of an embedded OLTP benchmark run.
#[derive(Clone, Debug)]
pub struct OltpEmbeddedOpts {
    /// Initial rows loaded in 1 000-row sync transactions (minimum 200).
    pub rows: usize,
    /// Point-read iterations per read benchmark.
    pub reads: usize,
    /// 100-row range-scan iterations per scan benchmark.
    pub scans: usize,
    /// Mixed 50/40/10 OLTP transactions with `Durability::Sync`.
    pub sync_ops: usize,
    /// Mixed 50/40/10 OLTP transactions with `Durability::Async`.
    pub async_ops: usize,
    /// Primary table storage (`Lsm`, `Column`, or `Reference`).
    pub storage: RowStorage,
    /// Deterministic RNG seed.
    pub seed: u64,
}

impl Default for OltpEmbeddedOpts {
    fn default() -> Self {
        Self {
            rows: 100_000,
            reads: 100_000,
            scans: 10_000,
            sync_ops: 3_000,
            async_ops: 30_000,
            storage: RowStorage::Lsm,
            seed: 1,
        }
    }
}

/// Throughput and latency percentiles for one measured operation.
#[derive(Clone, Debug)]
pub struct OpStats {
    /// Human-readable metric name.
    pub name: &'static str,
    /// Completed operations.
    pub ops: usize,
    /// Wall-clock duration in milliseconds.
    pub elapsed_ms: f64,
    /// Throughput in operations per second.
    pub ops_per_sec: f64,
    /// Median latency in microseconds.
    pub p50_us: f64,
    /// 99th-percentile latency in microseconds.
    pub p99_us: f64,
}

/// Complete report of one embedded OLTP benchmark run.
#[derive(Clone, Debug)]
pub struct OltpEmbeddedReport {
    /// Storage kind measured.
    pub storage: RowStorage,
    /// Initial row count.
    pub rows: usize,
    /// Bulk load elapsed time in milliseconds.
    pub load_ms: f64,
    /// Bulk load throughput in rows per second.
    pub load_rows_per_sec: f64,
    /// Total directory size after load (bytes).
    pub dir_bytes: u64,
    /// Non-WAL directory size after load (bytes).
    pub non_wal_bytes: u64,
    /// Per-workload latency and throughput metrics.
    pub ops: Vec<OpStats>,
    /// Black-box accumulator preventing dead-code elimination.
    pub sink: i64,
}

impl OltpEmbeddedReport {
    /// Renders a human-readable summary table.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "=== RizzDB Embedded OLTP ({:?}) ===", self.storage);
        #[allow(clippy::cast_precision_loss)]
        let dir_mib = self.dir_bytes as f64 / (1024.0 * 1024.0);
        #[allow(clippy::cast_precision_loss)]
        let non_wal_mib = self.non_wal_bytes as f64 / (1024.0 * 1024.0);
        let _ = writeln!(
            out,
            "{:<38} {:>9.0} rows/s | {:>7.1} ms | dir={:.2} MiB (non-WAL={:.2} MiB)",
            "1. Bulk load (1k/txn, Sync)",
            self.load_rows_per_sec,
            self.load_ms,
            dir_mib,
            non_wal_mib,
        );
        for op in &self.ops {
            let _ = writeln!(
                out,
                "{:<38} {:>9.0} ops/s  | p50={:>7.1} us | p99={:>7.1} us",
                op.name, op.ops_per_sec, op.p50_us, op.p99_us
            );
        }
        let _ = writeln!(out, "sink={}", self.sink);
        out
    }

    /// Renders a JSON object for comparison scripts (`scripts/bench/oltp-compare-sqlite.py`).
    pub fn render_json(&self) -> String {
        let ops: Vec<serde_json::Value> = self
            .ops
            .iter()
            .map(|o| {
                serde_json::json!({
                    "name": o.name,
                    "ops": o.ops,
                    "elapsed_ms": o.elapsed_ms,
                    "ops_per_sec": o.ops_per_sec,
                    "p50_us": o.p50_us,
                    "p99_us": o.p99_us,
                })
            })
            .collect();
        serde_json::json!({
            "storage": format!("{:?}", self.storage),
            "rows": self.rows,
            "load_ms": self.load_ms,
            "load_rows_per_sec": self.load_rows_per_sec,
            "dir_bytes": self.dir_bytes,
            "non_wal_bytes": self.non_wal_bytes,
            "ops": ops,
            "sink": self.sink,
        })
        .to_string()
    }
}

fn dir_sizes(path: &Path) -> (u64, u64) {
    let mut total = 0u64;
    let mut non_wal = 0u64;
    let Ok(rd) = std::fs::read_dir(path) else {
        return (0, 0);
    };
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            let len = meta.len();
            total += len;
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if !name_s.starts_with("wal.") && !name_s.ends_with(".wal") {
                non_wal += len;
            }
        }
    }
    (total, non_wal)
}

#[allow(clippy::cast_precision_loss)]
fn summarize(name: &'static str, lats_ns: &mut [u64], elapsed: Duration) -> OpStats {
    lats_ns.sort_unstable();
    let n = lats_ns.len();
    let p50 = if n == 0 {
        0.0
    } else {
        lats_ns[n / 2] as f64 / 1_000.0
    };
    let p99 = if n == 0 {
        0.0
    } else {
        lats_ns[(n * 99) / 100] as f64 / 1_000.0
    };
    let secs = elapsed.as_secs_f64().max(1e-9);
    OpStats {
        name,
        ops: n,
        elapsed_ms: secs * 1_000.0,
        ops_per_sec: n as f64 / secs,
        p50_us: p50,
        p99_us: p99,
    }
}

/// Runs the embedded OLTP benchmark in `dir` and returns the structured report.
///
/// # Panics
///
/// Panics if `dir` cannot be created or an engine operation returns an unexpected error.
#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
pub fn run_oltp_embedded(dir: &Path, opts: &OltpEmbeddedOpts) -> OltpEmbeddedReport {
    let n_rows = opts.rows.max(200);
    std::fs::create_dir_all(dir).expect("create bench dir");
    let vfs = Arc::new(StdVfs::new(dir).expect("create StdVfs"));
    let mut cfg = EngineConfig {
        row_storage: opts.storage,
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 1024 * 1024;
    let engine = Engine::create(vfs, cfg).expect("create engine");

    let (tid, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("accounts"),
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
                    name: "payload".into(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create table");
    let def = engine
        .begin_read_only()
        .table_def(tid)
        .expect("table_def")
        .clone();
    let sess = engine.session();

    // 1. Bulk load (1 000 rows/txn, Sync).
    let t_load = Instant::now();
    let batch = 1_000usize;
    let mut i = 0usize;
    while i < n_rows {
        let mut tx = sess.begin().expect("begin load");
        tx.set_durability(Durability::Sync);
        let end = (i + batch).min(n_rows);
        for id in i..end {
            let id_i64 = i64::try_from(id).expect("id fits i64");
            let payload = format!("user_{id:010}");
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id_i64),
                    Value::Int64(id_i64 * 10),
                    Value::text(&payload),
                ]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit load");
        i = end;
    }
    let load_elapsed = t_load.elapsed();
    let (dir_bytes, non_wal_bytes) = dir_sizes(dir);

    let mut rng = ChaCha8Rng::seed_from_u64(opts.seed);
    let mut sink: i64 = 0;
    let mut ops = Vec::new();
    let n_u64 = u64::try_from(n_rows).expect("rows fits u64");

    // 2a. Point read (1 txn/op, Txn API)
    let mut lats = vec![0u64; opts.reads];
    let t0 = Instant::now();
    for slot in &mut lats {
        let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
        let s0 = Instant::now();
        let tx = sess.begin().expect("begin");
        let (_, row) = tx
            .get_by_pk(tid, &[Value::Int64(id)])
            .expect("get_by_pk")
            .expect("row exists");
        if let Value::Int64(b) = row.values()[1] {
            sink = sink.wrapping_add(b);
        }
        *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    }
    ops.push(summarize(
        "2a. Point read (1 txn/op, Txn API)",
        &mut lats,
        t0.elapsed(),
    ));

    // 2b. Point read (1 txn, Txn API)
    {
        let tx = sess.begin().expect("begin");
        let t0 = Instant::now();
        for slot in &mut lats {
            let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
            let s0 = Instant::now();
            let (_, row) = tx
                .get_by_pk(tid, &[Value::Int64(id)])
                .expect("get_by_pk")
                .expect("row exists");
            if let Value::Int64(b) = row.values()[1] {
                sink = sink.wrapping_add(b);
            }
            *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
        ops.push(summarize(
            "2b. Point read (1 txn, Txn API)",
            &mut lats,
            t0.elapsed(),
        ));
    }

    // 2c. Point read (1 txn, projected API: balance only)
    {
        let tx = sess.begin().expect("begin");
        let cols = [ColumnId::new(1)];
        let t0 = Instant::now();
        for slot in &mut lats {
            let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
            let s0 = Instant::now();
            let (_, vals) = tx
                .get_by_pk_projected(tid, &[Value::Int64(id)], &cols)
                .expect("get_by_pk_projected")
                .expect("row exists");
            if let Value::Int64(b) = vals[0] {
                sink = sink.wrapping_add(b);
            }
            *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
        ops.push(summarize(
            "2c. Point read (1 txn, proj API)",
            &mut lats,
            t0.elapsed(),
        ));
    }

    // 2d. Point read (1 txn/op, PreparedSql)
    let prep_pt =
        prepare_sql("SELECT balance FROM accounts WHERE id = $1").expect("prepare point read");
    let t0 = Instant::now();
    for slot in &mut lats {
        let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
        let s0 = Instant::now();
        let ro = engine.begin_read_only();
        let rs = prep_pt
            .query(&ro, &[Value::Int64(id)])
            .expect("query point");
        if let Some(row) = rs.rows().next()
            && let Value::Int64(b) = row.get(0)
        {
            sink = sink.wrapping_add(b);
        }
        *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    }
    ops.push(summarize(
        "2d. Point read (prepared SQL)",
        &mut lats,
        t0.elapsed(),
    ));

    // 3a. Range scan 100 rows (RO API)
    let mut scan_lats = vec![0u64; opts.scans];
    let range_max = n_u64 - 100;
    let t0 = Instant::now();
    for slot in &mut scan_lats {
        let id = i64::try_from(rng.random_range(0..range_max)).expect("id");
        let s0 = Instant::now();
        let ro = engine.begin_read_only();
        let lo = Key::encode(&def, &[Value::Int64(id)]).expect("lo");
        let hi = Key::encode(&def, &[Value::Int64(id + 100)]).expect("hi");
        let rows = ro
            .scan_range(
                tid,
                &KeyRange {
                    lower: Bound::Included(lo),
                    upper: Bound::Excluded(hi),
                },
            )
            .expect("scan_range");
        assert_eq!(rows.len(), 100);
        for (_, row) in rows {
            if let Value::Int64(b) = row.values()[1] {
                sink = sink.wrapping_add(b);
            }
        }
        *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    }
    ops.push(summarize(
        "3a. Range scan 100 rows (RO API)",
        &mut scan_lats,
        t0.elapsed(),
    ));

    // 3b. Range scan 100 rows (PreparedSql)
    let prep_rng = prepare_sql("SELECT * FROM accounts WHERE id >= $1 AND id < $2")
        .expect("prepare range scan");
    let t0 = Instant::now();
    for slot in &mut scan_lats {
        let id = i64::try_from(rng.random_range(0..range_max)).expect("id");
        let s0 = Instant::now();
        let ro = engine.begin_read_only();
        let rs = prep_rng
            .query(&ro, &[Value::Int64(id), Value::Int64(id + 100)])
            .expect("query range");
        assert_eq!(rs.row_count(), 100);
        for row in rs.rows() {
            if let Value::Int64(b) = row.get(1) {
                sink = sink.wrapping_add(b);
            }
        }
        *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    }
    ops.push(summarize(
        "3b. Range scan 100 rows (prep SQL)",
        &mut scan_lats,
        t0.elapsed(),
    ));

    // 4a & 4b. Mixed OLTP (50% R / 40% U / 10% I) Sync and Async
    let mut next_id = i64::try_from(n_rows).expect("next_id");
    for (label, count, durability) in [
        (
            "4a. Mixed OLTP 50/40/10 (Sync)",
            opts.sync_ops,
            Durability::Sync,
        ),
        (
            "4b. Mixed OLTP 50/40/10 (Async)",
            opts.async_ops,
            Durability::Async,
        ),
    ] {
        let mut mix_lats = vec![0u64; count];
        let t0 = Instant::now();
        for slot in &mut mix_lats {
            let op: u32 = rng.random_range(0..100);
            let s0 = Instant::now();
            if op < 50 {
                let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
                let ro = engine.begin_read_only();
                let (_, row) = ro
                    .get_by_pk(tid, &[Value::Int64(id)])
                    .expect("read")
                    .expect("row");
                if let Value::Int64(b) = row.values()[1] {
                    sink = sink.wrapping_add(b);
                }
            } else if op < 90 {
                let id = i64::try_from(rng.random_range(0..n_u64)).expect("id");
                let mut tx = sess.begin().expect("begin");
                tx.set_durability(durability);
                let (rid, row) = tx
                    .get_by_pk(tid, &[Value::Int64(id)])
                    .expect("read for update")
                    .expect("row");
                let mut vals = row.values().to_vec();
                if let Value::Int64(ref mut b) = vals[1] {
                    *b += 1;
                }
                tx.update(tid, rid, Row::new(vals)).expect("update");
                tx.commit().expect("commit update");
            } else {
                let id = next_id;
                next_id += 1;
                let mut tx = sess.begin().expect("begin");
                tx.set_durability(durability);
                let payload = format!("user_{id:010}");
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::Int64(0),
                        Value::text(&payload),
                    ]),
                )
                .expect("insert");
                tx.commit().expect("commit insert");
            }
            *slot = u64::try_from(s0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
        ops.push(summarize(label, &mut mix_lats, t0.elapsed()));
    }

    // Smoke-check PreparedSql execute path once to ensure no unused import warning.
    let res = prep_pt
        .execute(&engine, &[Value::Int64(0)])
        .expect("prep execute");
    if let SqlResult::Query(rs) = res
        && let Value::Int64(b) = rs.to_rows()[0][0]
    {
        sink = sink.wrapping_add(b);
    }

    engine.close().expect("close engine");
    let load_secs = load_elapsed.as_secs_f64().max(1e-9);
    OltpEmbeddedReport {
        storage: opts.storage,
        rows: n_rows,
        load_ms: load_secs * 1_000.0,
        load_rows_per_sec: n_rows as f64 / load_secs,
        dir_bytes,
        non_wal_bytes,
        ops,
        sink,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oltp_embedded_smoke_and_json_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("rizzdb_oltp_embedded_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let opts = OltpEmbeddedOpts {
            rows: 300,
            reads: 100,
            scans: 20,
            sync_ops: 20,
            async_ops: 50,
            storage: RowStorage::Lsm,
            seed: 42,
        };
        let report = run_oltp_embedded(&dir, &opts);
        assert_eq!(report.rows, 300);
        assert_eq!(report.ops.len(), 8);
        assert!(report.dir_bytes > 0);
        let parsed: serde_json::Value =
            serde_json::from_str(&report.render_json()).expect("valid json");
        assert_eq!(parsed["rows"], 300);
        assert_eq!(parsed["ops"].as_array().expect("ops array").len(), 8);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
