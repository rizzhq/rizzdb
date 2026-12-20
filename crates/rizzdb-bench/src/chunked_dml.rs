//! Large-scale chunked SQL DML verification (`INSERT ... SELECT` and `UPDATE`) under a fixed
//! engine memory budget (`ADR-0081`).

#![allow(clippy::cast_precision_loss)]

use std::path::Path;
use std::time::Instant;

use rizzdb::{Database, DatabaseConfig, SqlResult};
use rizzdb_core::Value;

/// Configuration for [`run_chunked_dml`].
#[derive(Clone, Debug)]
pub struct ChunkedDmlOpts {
    /// Number of rows to bulk-load into `src`, copy via `INSERT ... SELECT`, and update.
    pub rows: u64,
    /// Engine memory budget in MiB (default: 256).
    pub memory_budget_mib: usize,
}

impl Default for ChunkedDmlOpts {
    fn default() -> Self {
        Self {
            rows: 10_000_000,
            memory_budget_mib: 256,
        }
    }
}

/// Measured result of [`run_chunked_dml`].
#[derive(Clone, Debug)]
pub struct ChunkedDmlReport {
    /// Row count processed.
    pub rows: u64,
    /// Configured engine memory budget in MiB.
    pub memory_budget_mib: usize,
    /// Bulk-load elapsed time in seconds.
    pub load_secs: f64,
    /// `INSERT INTO dst SELECT ... FROM src` elapsed time in seconds.
    pub insert_select_secs: f64,
    /// `UPDATE dst SET val = val + 1` elapsed time in seconds.
    pub update_secs: f64,
    /// Peak RSS (`VmHWM`) in MiB from `/proc/self/status`, if available.
    pub peak_rss_mib: Option<f64>,
    /// Verified row count after reopen.
    pub verified_rows: u64,
    /// Verified sum of `val` after reopen.
    pub verified_sum: i64,
}

impl ChunkedDmlReport {
    /// Formats a human-readable summary.
    pub fn render(&self) -> String {
        let rss = self
            .peak_rss_mib
            .map_or_else(|| "n/a".to_owned(), |m| format!("{m:.1} MiB"));
        format!(
            "chunked-dml ({} rows, budget {} MiB):\n  bulk_load:     {:.2}s\n  insert_select: {:.2}s\n  update:        {:.2}s\n  peak_rss:      {rss}\n  verified:      rows={} sum={}",
            self.rows,
            self.memory_budget_mib,
            self.load_secs,
            self.insert_select_secs,
            self.update_secs,
            self.verified_rows,
            self.verified_sum,
        )
    }

    /// Formats the report as JSON (`--json`).
    pub fn render_json(&self) -> String {
        serde_json::json!({
            "rows": self.rows,
            "memory_budget_mib": self.memory_budget_mib,
            "load_secs": self.load_secs,
            "insert_select_secs": self.insert_select_secs,
            "update_secs": self.update_secs,
            "peak_rss_mib": self.peak_rss_mib,
            "verified_rows": self.verified_rows,
            "verified_sum": self.verified_sum,
        })
        .to_string()
    }
}

fn read_vm_hwm_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

fn query_count_and_sum(db: &Database) -> (u64, i64) {
    let qr = db
        .query("SELECT COUNT(*) AS cnt, SUM(val) AS total FROM dst")
        .expect("verify select");
    assert_eq!(qr.len(), 1);
    let row = qr.row(0);
    let count = match row.get("cnt").expect("cnt column") {
        Value::Int64(n) => u64::try_from(*n).expect("non-negative count"),
        other => panic!("unexpected count value: {other:?}"),
    };
    let sum = match row.get("total").expect("total column") {
        Value::Int64(n) => *n,
        Value::Null => 0,
        other => panic!("unexpected sum value: {other:?}"),
    };
    (count, sum)
}

/// Runs a streaming `INSERT ... SELECT` and `UPDATE` over `opts.rows` rows under
/// `opts.memory_budget_mib` and verifies durability across reopen.
///
/// # Panics
///
/// Panics if any DDL, bulk load, SQL statement, reopen, or row/sum verification fails.
pub fn run_chunked_dml(dir: &Path, opts: &ChunkedDmlOpts) -> ChunkedDmlReport {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create chunked-dml dir");
    let budget_bytes = (opts.memory_budget_mib as u64) * 1024 * 1024;
    let cfg = DatabaseConfig {
        memory_budget: Some(budget_bytes),
        query_memory_limit: Some(opts.memory_budget_mib * 1024 * 1024),
        ..DatabaseConfig::default()
    };

    let (load_secs, insert_select_secs, update_secs) = {
        let db = Database::create_with(dir, cfg.clone()).expect("create database");
        db.execute("CREATE TABLE src (id BIGINT PRIMARY KEY, val BIGINT NOT NULL)")
            .expect("create src");
        db.execute("CREATE TABLE dst (id BIGINT PRIMARY KEY, val BIGINT NOT NULL)")
            .expect("create dst");

        let t0 = Instant::now();
        let rows_iter = (0..opts.rows).map(|i| {
            let id = i64::try_from(i).expect("row id fits i64");
            let val = id % 100;
            vec![Value::Int64(id), Value::Int64(val)]
        });
        let loaded = db.bulk_load("src", rows_iter).expect("bulk load src");
        assert_eq!(loaded as u64, opts.rows);
        let load_secs = t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        let ins = db
            .execute("INSERT INTO dst SELECT id, val FROM src")
            .expect("insert select");
        let insert_select_secs = t1.elapsed().as_secs_f64();
        match ins {
            SqlResult::Affected(n) => assert_eq!(n as u64, opts.rows),
            other => panic!("unexpected insert select result: {other:?}"),
        }

        let t2 = Instant::now();
        let upd = db
            .execute("UPDATE dst SET val = val + 1")
            .expect("update dst");
        let update_secs = t2.elapsed().as_secs_f64();
        match upd {
            SqlResult::Affected(n) => assert_eq!(n as u64, opts.rows),
            other => panic!("unexpected update result: {other:?}"),
        }

        (load_secs, insert_select_secs, update_secs)
    };

    let reopened = Database::open_with(dir, cfg).expect("reopen database");
    let (verified_rows, verified_sum) = query_count_and_sum(&reopened);
    let expected_sum: i64 = (0..opts.rows)
        .map(|i| i64::try_from(i % 100 + 1).expect("val fits i64"))
        .sum();
    assert_eq!(verified_rows, opts.rows, "reopen row count mismatch");
    assert_eq!(verified_sum, expected_sum, "reopen sum mismatch");

    ChunkedDmlReport {
        rows: opts.rows,
        memory_budget_mib: opts.memory_budget_mib,
        load_secs,
        insert_select_secs,
        update_secs,
        peak_rss_mib: read_vm_hwm_mib(),
        verified_rows,
        verified_sum,
    }
}
