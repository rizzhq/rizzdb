//! Multi-writer single-row commit throughput benchmark on a table with a full-text index,
//! comparing 100-byte vs. 100 KiB documents under concurrent writers.

#![allow(clippy::cast_precision_loss)]

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use rizzdb_log::StdVfs;
use rizzdb_txn::{Engine, EngineConfig, Maintenance, RowStorage};

/// Configuration for [`run_fts_write`].
#[derive(Clone, Debug)]
pub struct FtsWriteOpts {
    /// Number of concurrent writer threads (default: 16).
    pub writers: usize,
    /// Measurement window per document size in seconds (default: 3).
    pub seconds: u64,
    /// Small document body size in bytes (default: 100).
    pub small_bytes: usize,
    /// Large document body size in bytes (default: 100 * 1024).
    pub large_bytes: usize,
}

impl Default for FtsWriteOpts {
    fn default() -> Self {
        Self {
            writers: 16,
            seconds: 3,
            small_bytes: 100,
            large_bytes: 100 * 1024,
        }
    }
}

/// Measured throughput for one document size.
#[derive(Clone, Debug)]
pub struct FtsWriteCase {
    /// Document body size in bytes.
    pub doc_bytes: usize,
    /// Committed single-row transactions across all writers.
    pub commits: u64,
    /// Elapsed wall time in seconds.
    pub elapsed_secs: f64,
    /// Aggregate throughput in commits per second.
    pub tx_per_sec: f64,
}

/// Side-by-side comparison of small vs. large document commit throughput under concurrent writers.
#[derive(Clone, Debug)]
pub struct FtsWriteReport {
    /// Number of concurrent writer threads.
    pub writers: usize,
    /// Small-document measurement.
    pub small: FtsWriteCase,
    /// Large-document measurement.
    pub large: FtsWriteCase,
    /// `large.tx_per_sec / small.tx_per_sec`.
    pub ratio: f64,
}

impl FtsWriteReport {
    /// Formats a human-readable summary.
    pub fn render(&self) -> String {
        format!(
            "fts-write ({} writers):\n  {:>7} B: {:>8.1} tx/s ({} commits in {:.2}s)\n  {:>7} B: {:>8.1} tx/s ({} commits in {:.2}s)\n  ratio (large/small): {:.3} ({:+.1}%)",
            self.writers,
            self.small.doc_bytes,
            self.small.tx_per_sec,
            self.small.commits,
            self.small.elapsed_secs,
            self.large.doc_bytes,
            self.large.tx_per_sec,
            self.large.commits,
            self.large.elapsed_secs,
            self.ratio,
            (self.ratio - 1.0) * 100.0,
        )
    }

    /// Formats the report as JSON (`--json`).
    pub fn render_json(&self) -> String {
        serde_json::json!({
            "writers": self.writers,
            "small_bytes": self.small.doc_bytes,
            "small_commits": self.small.commits,
            "small_tx_per_sec": self.small.tx_per_sec,
            "large_bytes": self.large.doc_bytes,
            "large_commits": self.large.commits,
            "large_tx_per_sec": self.large.tx_per_sec,
            "ratio": self.ratio,
        })
        .to_string()
    }
}

fn make_body(target_bytes: usize, seed: usize) -> String {
    const WORDS: &[&str] = &[
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra",
        "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu", "storage", "engine",
        "commit", "pipeline", "index", "search", "query", "vector", "segment", "journal",
    ];
    let mut s = String::with_capacity(target_bytes + 16);
    let mut idx = seed;
    while s.len() < target_bytes {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(WORDS[idx % WORDS.len()]);
        idx = idx.wrapping_mul(1_103_515_245).wrapping_add(12_345);
    }
    s.truncate(target_bytes);
    s
}

fn run_case(dir: &Path, writers: usize, seconds: u64, doc_bytes: usize) -> FtsWriteCase {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create bench dir");
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Background { workers: 2 },
        ..EngineConfig::default()
    };
    let engine = Arc::new(
        Engine::create(Arc::new(StdVfs::new(dir).expect("vfs")), cfg).expect("create engine"),
    );
    let def = TableDefInput {
        name: rizzdb_core::ObjectName::in_public("docs"),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "title".into(),
                data_type: DataType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "body".into(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
    };
    let (table_id, _) = engine.create_table(def).expect("create table");
    engine
        .create_fulltext_index(
            "docs_fts",
            table_id,
            vec![ColumnId::new(1), ColumnId::new(2)],
        )
        .expect("create fts index");

    let start_barrier = Arc::new(Barrier::new(writers + 1));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let total_commits = Arc::new(AtomicU64::new(0));
    let next_id = Arc::new(AtomicU64::new(1));

    let mut handles = Vec::with_capacity(writers);
    for w in 0..writers {
        let engine = Arc::clone(&engine);
        let barrier = Arc::clone(&start_barrier);
        let done = Arc::clone(&done);
        let total_commits = Arc::clone(&total_commits);
        let next_id = Arc::clone(&next_id);
        let body = make_body(doc_bytes, w.wrapping_mul(997) + 1);
        let title = format!("document title writer {w}");
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut local = 0u64;
            while !done.load(Ordering::Relaxed) {
                let id = next_id.fetch_add(1, Ordering::Relaxed) as i64;
                let mut txn = engine.begin();
                let row = Row::new(vec![
                    Value::Int64(id),
                    Value::text(&title),
                    Value::text(&body),
                ]);
                txn.insert(table_id, row).expect("insert");
                txn.commit().expect("commit");
                local += 1;
            }
            total_commits.fetch_add(local, Ordering::Relaxed);
        }));
    }

    start_barrier.wait();
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(seconds));
    done.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().expect("writer join");
    }
    let elapsed_secs = t0.elapsed().as_secs_f64();
    let commits = total_commits.load(Ordering::Relaxed);
    let _ = Arc::try_unwrap(engine).expect("sole engine owner").close();
    let _ = std::fs::remove_dir_all(dir);
    FtsWriteCase {
        doc_bytes,
        commits,
        elapsed_secs,
        tx_per_sec: commits as f64 / elapsed_secs.max(1e-9),
    }
}

/// Runs the small vs. large document FTS write throughput comparison.
pub fn run_fts_write(dir: &Path, opts: &FtsWriteOpts) -> FtsWriteReport {
    let small = run_case(
        &dir.join("small"),
        opts.writers,
        opts.seconds,
        opts.small_bytes,
    );
    let large = run_case(
        &dir.join("large"),
        opts.writers,
        opts.seconds,
        opts.large_bytes,
    );
    let ratio = if small.tx_per_sec > 0.0 {
        large.tx_per_sec / small.tx_per_sec
    } else {
        0.0
    };
    FtsWriteReport {
        writers: opts.writers,
        small,
        large,
        ratio,
    }
}
