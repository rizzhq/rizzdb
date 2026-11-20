//! `nexdb-experiment scan-costs --dir D --lines N [--reps K]` (Phase 25 item A0, exit 3: "the
//! model is provisional"; local only): the constants of the analytics cost model measured on
//! today's code, in a release build, on the `eshop-analytics` table (column-primary
//! `order_lines`, compacted by `lsm_compact_all`, reopened):
//!
//! - **the per-row `BatchStream::pull` cost**: a stream replaying the scan's chunks
//!   ([`nexdb_txn::BatchStream::replay`]), so no storage read is timed;
//! - **the executor's per-row (`rows`, `group_of`, sums) and per-batch costs**: Q1 and Q2 run
//!   over recorded batches ([`Recorded`]) of 8 192 rows (today's stream) and of 1 024 rows
//!   (a chunk moved through), the per-batch cost from the difference;
//! - **the per-`next_chunk` fixed cost**: the same table-columns stream at `work_batch`
//!   1 024 and 65 536, the time difference over the difference in calls (spec finding R4-M3);
//! - **an `extend_from_slice` replica**: an `i64` vector plus a `Vec<bool>` validity, chunks
//!   of 1 024 values appended into 8 192-value batches (the bulk append's cost per value);
//! - Q1–Q3 end to end, for reference.
//!
//! Every figure is the median of `reps` runs, the alternatives interleaved.

#![allow(clippy::print_stdout)]

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_core::query::Query;
use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, KeyRange, ProjectionDef, ProjectionId, Result, Row, RowId,
    TableDef, TableId, Value, ValueRange,
};
use nexdb_query::{Batches, Reader};
use nexdb_txn::{Engine, Txn};

/// What [`scan_costs`] measured (medians, nanoseconds unless named otherwise).
#[derive(Debug, Default)]
pub struct ScanCosts {
    /// Lines in the table.
    pub lines: u64,
    /// Repetitions per figure.
    pub reps: usize,
    /// `BatchStream::pull` per row, today's per-row path: `[amount]`, `[category, amount]`.
    pub pull_per_row: [f64; 2],
    /// The table-columns stream (scan + pull) per row, `[amount]`, `[category, amount]`.
    pub stream_per_row: [f64; 2],
    /// The stream at `work_batch` 1 024 and 65 536 (`[category, amount]`), ms, and the
    /// per-`next_chunk` fixed cost derived from them.
    pub work_batch_ms: [f64; 2],
    /// `(t(1 024) − t(65 536)) / (calls(1 024) − calls(65 536))`.
    pub per_next_chunk: f64,
    /// The spread (fastest, slowest run) of the 1 024 and 65 536 streams, ms.
    pub work_batch_spread_ms: [[f64; 2]; 2],
    /// The same at `work_batch` 64 against 65 536 (sixteen times the calls, so the fixed cost
    /// rises above the run-to-run spread of today's per-row merge): ms, then per call.
    pub work_batch_64_ms: f64,
    /// `(t(64) − t(65 536)) / (calls(64) − calls(65 536))`.
    pub per_next_chunk_64: f64,
    /// Executor, Q1 (no grouping) and Q2 (grouped): per row.
    pub executor_per_row: [f64; 2],
    /// Executor, Q1 and Q2: per batch.
    pub executor_per_batch: [f64; 2],
    /// Executor times over 8 192- and 1 024-row batches, Q1 then Q2, ms.
    pub executor_ms: [[f64; 2]; 2],
    /// `GROUP_KEY_VALUES` of one Q2 run over 8 192-row batches.
    pub q2_group_keys: u64,
    /// Phase 25a item A9: the rows of Q2's replay (8 192-row batches) the typed kernel folded.
    pub q2_kernel_rows: u64,
    /// The `extend_from_slice` replica per value (`i64` and its validity bit).
    pub extend_per_value: f64,
    /// Q1–Q3 end to end (warm), ms.
    pub queries_ms: [f64; 3],
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

#[allow(clippy::cast_precision_loss)]
fn ns(d: Duration) -> f64 {
    d.as_nanos() as f64
}

/// A reader whose table-columns stream replays recorded batches (the rest delegates to a
/// `Txn`): the executor's own work, without a scan.
pub struct Recorded<'a> {
    tx: &'a Txn<'a>,
    batches: RefCell<Vec<Batch>>,
}

fn unsupported<T>() -> Result<T> {
    Err(Error::Unsupported {
        message: "not a path of the recorded reader".to_owned(),
    })
}

impl Reader for Recorded<'_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        self.tx.table(name)
    }
    fn table_def(&self, t: TableId) -> Result<TableDef> {
        self.tx.table_def(t)
    }
    fn projections_of(&self, _t: TableId) -> Vec<ProjectionDef> {
        Vec::new()
    }
    fn indexes_of(&self, _t: TableId) -> Vec<IndexDef> {
        Vec::new()
    }
    fn scan(&self, _t: TableId) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn get_by_pk(&self, _t: TableId, _key: &[Value]) -> Result<Option<(RowId, Row)>> {
        unsupported()
    }
    fn scan_range(&self, _t: TableId, _range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn scan_projection(&self, _p: ProjectionId, _f: Option<&ValueRange>) -> Result<Batch> {
        unsupported()
    }
    fn scan_projection_columns(
        &self,
        _p: ProjectionId,
        _columns: &[ColumnId],
        _f: Option<&ValueRange>,
    ) -> Result<Batch> {
        unsupported()
    }
    fn index_lookup(&self, _i: nexdb_core::IndexId, _v: &Value) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn index_scan(
        &self,
        _i: nexdb_core::IndexId,
        _v: &Value,
        _columns: &[ColumnId],
    ) -> Result<Batch> {
        unsupported()
    }
    fn scan_table_columns(
        &self,
        _t: TableId,
        _columns: &[ColumnId],
        _f: Option<&ValueRange>,
    ) -> Result<Batch> {
        unsupported()
    }
    fn table_columns<'r>(
        &'r self,
        _t: TableId,
        _columns: &'r [ColumnId],
        _filter: Option<&'r ValueRange>,
    ) -> Result<Batches<'r>> {
        let batches = std::mem::take(&mut *self.batches.borrow_mut());
        Ok(Box::new(batches.into_iter().map(Ok)))
    }
}

/// `batches` cut into batches of at most `rows` rows.
fn rechunk(batches: &[Batch], rows: usize) -> Vec<Batch> {
    let mut out = Vec::new();
    for b in batches {
        let mut from = 0;
        while from < b.row_ids.len() {
            let to = (from + rows).min(b.row_ids.len());
            let mut c = Batch {
                row_ids: b.row_ids[from..to].to_vec(),
                columns: b
                    .columns
                    .iter()
                    .map(|c| nexdb_core::Column::empty(c.data_type()))
                    .collect(),
            };
            for (dst, src) in c.columns.iter_mut().zip(&b.columns) {
                for j in from..to {
                    dst.push_from(src, j);
                }
            }
            out.push(c);
            from = to;
        }
    }
    out
}

/// `batches` concatenated and cut again into batches of `rows` rows (the last shorter): since
/// Phase 25a item A6b's move-through a drained stream already yields 1 024-row batches, so the
/// executor's per-row and per-batch costs are separated over 8 192-row and 1 024-row sets.
fn regroup(batches: &[Batch], rows: usize) -> Vec<Batch> {
    let mut out: Vec<Batch> = Vec::new();
    for b in batches {
        let mut from = 0;
        while from < b.row_ids.len() {
            if out.last().is_none_or(|l| l.row_ids.len() == rows) {
                out.push(Batch {
                    row_ids: Vec::with_capacity(rows),
                    columns: b
                        .columns
                        .iter()
                        .map(|c| nexdb_core::Column::with_capacity(c.data_type(), rows))
                        .collect(),
                });
            }
            let last = out.last_mut().expect("a batch");
            let to = (from + rows - last.row_ids.len()).min(b.row_ids.len());
            last.row_ids.extend_from_slice(&b.row_ids[from..to]);
            for (dst, src) in last.columns.iter_mut().zip(&b.columns) {
                dst.append(src, from..to);
            }
            from = to;
        }
    }
    out
}

fn drain(tx: &Txn<'_>, t: TableId, columns: &[ColumnId]) -> (Vec<Batch>, Duration) {
    let t0 = Instant::now();
    let batches: Vec<Batch> = tx
        .table_columns(t, columns, None)
        .expect("stream")
        .map(|b| b.expect("batch"))
        .collect();
    (batches, t0.elapsed())
}

/// The analytics queries, Q1–Q3 (`eshop::analytics_query_defs`).
fn queries(from_day: i64) -> [Query; 3] {
    crate::eshop::analytics_query_defs(from_day)
}

/// The replica of a bulk append: `n` values in chunks of `chunk` appended to batches of
/// `batch` values (`extend_from_slice` of the data and of the validity). Returns ns/value.
fn extend_replica(n: usize, chunk: usize, batch: usize) -> f64 {
    let src: Vec<i64> = (0..chunk as i64).collect();
    let valid = vec![true; chunk];
    let t0 = Instant::now();
    let mut out: Vec<(Vec<i64>, Vec<bool>)> = Vec::new();
    let mut cur = (Vec::with_capacity(batch), Vec::with_capacity(batch));
    let mut done = 0;
    while done < n {
        cur.0.extend_from_slice(&src);
        cur.1.extend_from_slice(&valid);
        done += chunk;
        if cur.0.len() >= batch {
            out.push(std::mem::replace(
                &mut cur,
                (Vec::with_capacity(batch), Vec::with_capacity(batch)),
            ));
        }
    }
    out.push(cur);
    let d = t0.elapsed();
    std::hint::black_box(&out);
    #[allow(clippy::cast_precision_loss)]
    let per = ns(d) / n as f64;
    per
}

/// Phase 25 item A0's local measurement (module doc). `dir` must be empty: the table is
/// built there by [`crate::eshop::analytics`] (`lines` lines, `seed`), then reopened.
///
/// # Panics
///
/// On engine or file errors.
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
pub fn scan_costs(dir: &std::path::Path, lines: i64, reps: usize, seed: u64) -> ScanCosts {
    // A directory that already holds the table (an earlier run's) is reused.
    let reuse = std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some());
    if reuse {
        println!("scan-costs: reusing the table in {}", dir.display());
    } else {
        let built = crate::eshop::analytics(dir, lines, None, seed);
        println!(
            "scan-costs: {lines} lines loaded in {:?}, compacted in {:?}; warm Q1-Q3 {:?}",
            built.load, built.compact, built.warm
        );
    }
    let open = |work_batch: usize| {
        let vfs = Arc::new(nexdb_log::StdVfs::new(dir).expect("directory"));
        let mut config = crate::eshop::config(nexdb_txn::EngineConfig::default());
        config.test.work_batch = work_batch;
        Engine::open(vfs, config).expect("reopen")
    };
    let mut out = ScanCosts {
        lines: u64::try_from(lines).expect("lines"),
        reps,
        ..ScanCosts::default()
    };
    let rows = lines as f64;
    let engine = open(nexdb_txn::locks::WORK_BOUND);
    let wide = open(65_536);
    let narrow = open(64);
    let tx = engine.begin_read_only();
    let t = tx.table("order_lines").expect("order_lines");
    let def = tx.table_def(t).expect("def");
    let id = |name: &str| {
        ColumnId::new(
            u16::try_from(
                def.columns
                    .iter()
                    .position(|c| c.name == name)
                    .expect("column"),
            )
            .expect("fits"),
        )
    };
    let shapes = [vec![id("amount")], vec![id("category"), id("amount")]];
    // Warm the page cache.
    for cols in &shapes {
        drop(drain(&tx, t, cols));
    }
    // The stream (scan + pull) and the pull alone, per shape.
    for (k, cols) in shapes.iter().enumerate() {
        let (batches, _) = drain(&tx, t, cols);
        let chunks = rechunk(&batches, nexdb_txn::locks::WORK_BOUND);
        let (mut stream, mut pull) = (Vec::new(), Vec::new());
        for _ in 0..reps {
            stream.push(ns(drain(&tx, t, cols).1));
            let replay = chunks.clone();
            let t0 = Instant::now();
            let n: usize = nexdb_txn::BatchStream::replay(&tx, t, cols, replay)
                .expect("replay")
                .map(|b| b.expect("batch").row_ids.len())
                .sum();
            pull.push(ns(t0.elapsed()));
            assert_eq!(n as f64, rows, "the replay returns every row");
        }
        out.stream_per_row[k] = median(stream) / rows;
        out.pull_per_row[k] = median(pull) / rows;
    }
    // The per-`next_chunk` cost: work_batch 1 024 against 65 536, interleaved.
    {
        let wtx = wide.begin_read_only();
        let cols = &shapes[1];
        drop(drain(&wtx, t, cols));
        let ntx = narrow.begin_read_only();
        drop(drain(&ntx, t, cols));
        let (mut narrow_t, mut wide_t, mut tiny_t) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..reps {
            narrow_t.push(ns(drain(&tx, t, cols).1));
            wide_t.push(ns(drain(&wtx, t, cols).1));
            tiny_t.push(ns(drain(&ntx, t, cols).1));
        }
        let spread = |v: &[f64]| {
            [
                v.iter().copied().fold(f64::MAX, f64::min) / 1e6,
                v.iter().copied().fold(0.0, f64::max) / 1e6,
            ]
        };
        out.work_batch_spread_ms = [spread(&narrow_t), spread(&wide_t)];
        let (a, b, c) = (median(narrow_t), median(wide_t), median(tiny_t));
        let calls = |batch: f64| (rows / batch).ceil();
        out.work_batch_ms = [a / 1e6, b / 1e6];
        out.per_next_chunk = (a - b) / (calls(1_024.0) - calls(65_536.0));
        out.work_batch_64_ms = c / 1e6;
        out.per_next_chunk_64 = (c - b) / (calls(64.0) - calls(65_536.0));
    }
    // The executor over recorded batches of 8 192 and 1 024 rows.
    let from_day = crate::eshop::analytics_from_day();
    for (k, q) in queries(from_day).iter().take(2).enumerate() {
        let (drained, _) = drain(&tx, t, &shapes[k]);
        let batches = regroup(&drained, 8_192);
        let small = regroup(&drained, 1_024);
        let counts = [batches.len() as f64, small.len() as f64];
        let mut times = [Vec::new(), Vec::new()];
        for _ in 0..reps {
            for (i, set) in [&batches, &small].into_iter().enumerate() {
                let reader = Recorded {
                    tx: &tx,
                    batches: RefCell::new(set.clone()),
                };
                let keys0 = nexdb_query::group_key_values();
                let kernel0 = nexdb_query::kernel_rows();
                let t0 = Instant::now();
                let r = nexdb_query::execute(
                    &reader,
                    &q.clone()
                        .force_access_path(nexdb_core::query::AccessPath::TableColumns),
                )
                .expect("replayed query");
                times[i].push(ns(t0.elapsed()));
                std::hint::black_box(r);
                if k == 1 && i == 0 {
                    out.q2_group_keys = nexdb_query::group_key_values() - keys0;
                    out.q2_kernel_rows = nexdb_query::kernel_rows() - kernel0;
                }
            }
        }
        let [big_t, small_t] = times.map(median);
        let per_batch = (small_t - big_t) / (counts[1] - counts[0]);
        out.executor_ms[k] = [big_t / 1e6, small_t / 1e6];
        out.executor_per_batch[k] = per_batch;
        out.executor_per_row[k] = (big_t - per_batch * counts[0]) / rows;
    }
    out.extend_per_value = median(
        (0..reps)
            .map(|_| extend_replica(10_000_000, 1_024, 8_192))
            .collect(),
    );
    for (k, q) in queries(from_day).iter().enumerate() {
        out.queries_ms[k] = median(
            (0..reps)
                .map(|_| {
                    let t0 = Instant::now();
                    std::hint::black_box(nexdb_query::execute(&tx, q).expect("query"));
                    ns(t0.elapsed()) / 1e6
                })
                .collect(),
        );
    }
    out
}
