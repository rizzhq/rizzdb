//! `rizzdb-experiment scan-costs --dir D --lines N [--reps K]` (Phase 25 item A0, exit 3: "the
//! model is provisional"; local until Phase 27): the constants of the analytics cost model measured on
//! today's code, in a release build, on the `eshop-analytics` table (column-primary
//! `order_lines`, compacted by `lsm_compact_all`, reopened):
//!
//! - **the per-row `BatchStream::pull` cost**: a stream replaying the scan's chunks
//!   ([`rizzdb_txn::BatchStream::replay`]), so no storage read is timed;
//! - **the executor's per-row (`rows`, `group_of`, sums) and per-batch costs**: Q1 and Q2 run
//!   over recorded batches ([`Recorded`]) of 8 192 rows (today's stream) and of 1 024 rows
//!   (a chunk moved through), the per-batch cost from the difference;
//! - **the per-`next_chunk` fixed cost**: the same table-columns stream at `work_batch`
//!   1 024 and 65 536, the time difference over the difference in calls (spec finding R4-M3);
//! - **an `extend_from_slice` replica**: an `i64` vector plus a `Vec<bool>` validity, chunks
//!   of 1 024 values appended into 8 192-value batches (the bulk append's cost per value);
//! - Q1–Q3 end to end, for reference;
//! - Phase 27 item 27a/1: **Q3's per-step cost** ([`q3_steps`], [`Q3Steps`]): bench-side
//!   replicas of the column scan's steps for Q3 over the table's run files, the stream, the
//!   executor, summed against Q3's measured warm time (exit 1: within 10 %).
//!
//! Every figure is the median of `reps` runs, the alternatives interleaved. Since Phase 27 it
//! also runs on the gateway (suite `q3-profile`, `--dir` on the VM's disk).

#![allow(clippy::print_stdout)]

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rizzdb_core::{
    Batch, ColumnId, Error, IndexDef, KeyRange, Result, Row, RowId, TableDef, TableId, Value,
    ValueRange,
};
use rizzdb_query::Query;
use rizzdb_query::{Batches, Reader};
use rizzdb_txn::{Engine, Txn};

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
    /// Phase 27 item 27a/1: Q3's per-step cost ([`q3_steps`]).
    pub q3: Q3Steps,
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
    /// Phase 27 item 27a/1: the columns and pushdown of the last `table_columns` call.
    seen: RefCell<Option<(Vec<ColumnId>, Vec<ValueRange>)>>,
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
    fn table_columns<'r>(
        &'r self,
        _t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        *self.seen.borrow_mut() = Some((columns.to_vec(), filter.to_vec()));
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
                    .map(|c| rizzdb_core::Column::empty(c.data_type()))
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
                        .map(|c| rizzdb_core::Column::with_capacity(c.data_type(), rows))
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
        .table_columns(t, columns, &[])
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

/// `from`'s files (a closed database, its `LOCK` left out) copied into `to`, emptied first.
fn copy_table(from: &std::path::Path, to: &std::path::Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).expect("copy directory");
    for e in std::fs::read_dir(from).expect("table directory").flatten() {
        if e.file_name() != std::ffi::OsStr::new(rizzdb_log::LOCK_FILE)
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            std::fs::copy(e.path(), to.join(e.file_name())).expect("copy a table file");
        }
    }
}

/// Phase 25 item A0's measurement (module doc). `dir` must be empty: the table is
/// built there by [`crate::eshop::analytics`] (`lines` lines, `seed`), then reopened.
///
/// # Panics
///
/// On engine or file errors.
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
pub fn scan_costs(dir: &std::path::Path, lines: i64, reps: usize, seed: u64) -> ScanCosts {
    // A directory that already holds the table (an earlier run's) is reused.
    // `LOCK` alone (left by a failed open) is not a table.
    let reuse = std::fs::read_dir(dir).is_ok_and(|d| {
        d.flatten()
            .any(|e| e.file_name() != std::ffi::OsStr::new(rizzdb_log::LOCK_FILE))
    });
    if reuse {
        println!("scan-costs: reusing the table in {}", dir.display());
    } else {
        let built = crate::eshop::analytics(dir, lines, None, seed);
        println!(
            "scan-costs: {lines} lines loaded in {:?}, compacted in {:?}; warm Q1-Q3 {:?}",
            built.load, built.compact, built.warm
        );
    }
    // Phase 27 item 27a/1: since Phase 26's directory lock one directory holds one engine,
    // so the engines at the other work batches open copies of the table (siblings of `dir`
    // named `<dir>.wb<N>`, replaced on every run).
    let open = |work_batch: usize| {
        let at = if work_batch == rizzdb_txn::locks::WORK_BOUND {
            dir.to_path_buf()
        } else {
            let copy = std::path::PathBuf::from(format!("{}.wb{work_batch}", dir.display()));
            copy_table(dir, &copy);
            copy
        };
        let vfs = Arc::new(rizzdb_log::StdVfs::new(&at).expect("directory"));
        let mut config = crate::eshop::config(rizzdb_txn::EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..rizzdb_txn::EngineConfig::default()
        });
        config.test.work_batch = work_batch;
        Engine::open(vfs, config).expect("reopen")
    };
    let mut out = ScanCosts {
        lines: u64::try_from(lines).expect("lines"),
        reps,
        ..ScanCosts::default()
    };
    let rows = lines as f64;
    let engine = open(rizzdb_txn::locks::WORK_BOUND);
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
        let chunks = rechunk(&batches, rizzdb_txn::locks::WORK_BOUND);
        let (mut stream, mut pull) = (Vec::new(), Vec::new());
        for _ in 0..reps {
            stream.push(ns(drain(&tx, t, cols).1));
            let replay = chunks.clone();
            let t0 = Instant::now();
            let n: usize = rizzdb_txn::BatchStream::replay(&tx, t, cols, replay)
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
                    seen: RefCell::new(None),
                };
                let keys0 = rizzdb_query::group_key_values();
                let kernel0 = rizzdb_query::kernel_rows();
                let t0 = Instant::now();
                let r = rizzdb_query::execute(
                    &reader,
                    &q.clone()
                        .force_access_path(rizzdb_query::AccessPath::TableColumns),
                )
                .expect("replayed query");
                times[i].push(ns(t0.elapsed()));
                std::hint::black_box(r);
                if k == 1 && i == 0 {
                    out.q2_group_keys = rizzdb_query::group_key_values() - keys0;
                    out.q2_kernel_rows = rizzdb_query::kernel_rows() - kernel0;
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
                    std::hint::black_box(rizzdb_query::execute(&tx, q).expect("query"));
                    ns(t0.elapsed()) / 1e6
                })
                .collect(),
        );
    }
    out.q3 = q3_steps(&engine, &wide, reps);
    out
}

// ---- Phase 27 item 27a/1: Q3's step replicas ------------------------------------------------

/// Q3's steps as [`Q3Steps::steps_ms`] lists them.
pub const Q3_STEPS: [&str; 8] = [
    "chunks: read, CRC and structural check of the 3 slots; group load (per group)",
    "slice setup: heads, meta clone, zone test, puts and positions (per slice)",
    "filter decode and test: `day` select_i64, fused check, bounds into `kept` (per row)",
    "filter test: none since 27a/2 (in the decode step's unpack loop; per row)",
    "gather: row ids, `day` picked, `category`/`amount` gathered (per kept row)",
    "per call: next_chunk's output columns and chunk (per call)",
    "stream: BatchStream over the chunks (bulk append into batches)",
    "executor: plan and typed kernel over the stream's batches",
];

/// Phase 27 item 27a/1 (spec, "Item 27a/1"; exit 1): Q3's per-step cost, measured with
/// bench-side replicas of its steps (no timer in the engine), so that the steps sum to Q3's
/// measured warm time.
///
/// The scan's replicas run the steps of `LsmColumnScan::next_chunk` for Q3's bulk slices
/// (`colscan.rs`: `slice`, `emit_puts`, `decode_over`, `folded`) over the table's real run
/// files: each group's three slot chunks read with `RunHandle::chunk_for_scan_read` (the scan's
/// own read, CRC and structural check), `ValueChunk::decode_range` with the slot's
/// `FusedCheck`, the raw `i64` bounds of `ValueRange::i64_bounds`, `ValueChunk::gather` and
/// `Column::gather`, in slices cut as the scan cuts them (at most `work_batch` sequences a
/// call, a slice ending at its group's end). Each pass adds one step to the previous pass
/// (medians, interleaved); a step's cost is the difference of two passes. The last pass's
/// chunks must equal the real scan's output (checked). The stream replays them through
/// `BatchStream::replay_through`; the executor runs Q3 over the real stream's recorded
/// batches ([`Recorded`]).
#[derive(Debug, Default)]
pub struct Q3Steps {
    /// Lines examined (the table).
    pub lines: u64,
    /// Groups, slices, `next_chunk` calls and kept rows of one scan.
    pub groups: u64,
    /// See [`Q3Steps::groups`].
    pub slices: u64,
    /// See [`Q3Steps::groups`].
    pub calls: u64,
    /// See [`Q3Steps::groups`].
    pub kept: u64,
    /// Batches the stream yields.
    pub batches: u64,
    /// The cumulative scan passes (steps 1–6 of [`Q3_STEPS`]), ms.
    pub passes_ms: [f64; 6],
    /// The steps of [`Q3_STEPS`], ms.
    pub steps_ms: [f64; 8],
    /// Their sum, ms.
    pub sum_ms: f64,
    /// Q3 end to end (`rizzdb_query::execute`, warm), ms.
    pub q3_ms: f64,
    /// The real scan and stream of Q3 (`Txn::table_columns` with the pushdown, drained), at
    /// `work_batch` 1 024 and 65 536, ms.
    pub scan_ms: [f64; 2],
    /// `(scan(1 024) − scan(65 536)) / (calls(1 024) − calls(65 536))`, ns (the per-call cost
    /// at Q3's shape, lever L2's evidence; reported beside the replica's per-call step, not
    /// summed: it also holds the per-slice work of the slices a wider call merges).
    pub per_call_measured: f64,
}

impl Q3Steps {
    /// The breakdown as a Markdown table: each step in ms, ns per examined row and µs per
    /// group, then the sum against the measured Q3.
    #[allow(clippy::cast_precision_loss)]
    pub fn table(&self) -> String {
        let rows = self.lines.max(1) as f64;
        let groups = self.groups.max(1) as f64;
        let mut out = format!(
            "Q3 steps ({} lines, {} groups, {} slices, {} calls, {} kept rows, {} batches)\n\
             | Step | ms | ns/row | µs/group | share of Q3 |\n| --- | --- | --- | --- | --- |\n",
            self.lines, self.groups, self.slices, self.calls, self.kept, self.batches
        );
        let q3 = self.q3_ms.max(f64::MIN_POSITIVE);
        for (name, ms) in Q3_STEPS.iter().zip(self.steps_ms) {
            out.push_str(&format!(
                "| {name} | {ms:.3} | {:.2} | {:.2} | {:.1} % |\n",
                ms * 1e6 / rows,
                ms * 1e3 / groups,
                100.0 * ms / q3
            ));
        }
        out.push_str(&format!(
            "| **sum** | {:.3} | {:.2} | {:.2} | {:.1} % |\n",
            self.sum_ms,
            self.sum_ms * 1e6 / rows,
            self.sum_ms * 1e3 / groups,
            100.0 * self.sum_ms / q3
        ));
        out.push_str(&format!(
            "Q3 measured (warm, median): {:.3} ms ({:.2} ns/row); sum / measured = {:.3} ({})\n\
             scan replica (passes + stream) {:.3} ms against the real scan and stream {:.3} ms \
             (work_batch 1024; 65536: {:.3} ms); per call measured (1024 vs 65536): {:.0} ns\n",
            self.q3_ms,
            self.q3_ms * 1e6 / rows,
            self.sum_ms / q3,
            if (self.sum_ms / q3 - 1.0).abs() <= 0.10 {
                "within 10 %"
            } else {
                "NOT within 10 %"
            },
            self.passes_ms[5] + self.steps_ms[6],
            self.scan_ms[0],
            self.scan_ms[1],
            self.per_call_measured
        ));
        out
    }
}

/// One `next_chunk`'s output (`colscan.rs` `Out`).
struct Out {
    row_ids: Vec<RowId>,
    columns: Vec<rizzdb_core::Column>,
}

impl Out {
    fn new(types: &[rizzdb_core::DataType], rows: usize) -> Self {
        Self {
            row_ids: Vec::with_capacity(rows),
            columns: types
                .iter()
                .map(|t| rizzdb_core::Column::with_capacity(*t, rows))
                .collect(),
        }
    }
}

impl Out {
    /// Emptied, its capacity kept.
    fn clear(&mut self) {
        use rizzdb_core::ColumnVec;
        self.row_ids.clear();
        for c in &mut self.columns {
            // The parts cleared and rebuilt into a checked column, or a new column (Phase 29a).
            let t = c.data_type();
            let (mut data, mut validity) =
                std::mem::replace(c, rizzdb_core::Column::empty(t)).into_parts();
            let kept = match &mut data {
                ColumnVec::Int64(v) => {
                    v.clear();
                    true
                }
                ColumnVec::Float64(v) => {
                    v.clear();
                    true
                }
                ColumnVec::Bool(v) => {
                    v.clear();
                    true
                }
                _ => false,
            };
            *c = if kept {
                validity.clear();
                rizzdb_core::Column::typed(t, data, validity)
            } else {
                rizzdb_core::Column::with_capacity(t, validity.capacity())
            };
        }
    }
}

/// The scan's chunks of one pass: `(batch, examined_through)` per `next_chunk` call.
type Chunks = Vec<(Batch, Option<RowId>)>;

/// The Q3 scan replica's inputs: the row tree's runs and the scan's slots
/// (`LsmColumnScan::new`: the output columns, then the filter column if it is not one).
struct Q3Replica {
    runs: Vec<Arc<rizzdb_lsm::RunHandle>>,
    specs: Arc<[rizzdb_lsm::colblock::ColumnSpec]>,
    /// Table column positions: the outputs, then the filter's if it is not an output.
    slots: Vec<usize>,
    /// The output columns' types.
    types: Vec<rizzdb_core::DataType>,
    /// The filter's index in `slots`.
    fk: usize,
    range: ValueRange,
    /// `work_batch`.
    max: usize,
}

/// The passes of [`Q3Replica::pass`]: each adds the step of [`Q3_STEPS`] with its number.
const CHUNKS: u8 = 1;
const SLICES: u8 = 2;
const DECODE: u8 = 3;
const TEST: u8 = 4;
const GATHER: u8 = 5;
const CALL: u8 = 6;

/// What one pass counted.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
struct PassCounts {
    groups: u64,
    slices: u64,
    calls: u64,
    kept: u64,
}

impl Q3Replica {
    /// The replica of Q3's scan up to step `level` (module constants); returns its time, the
    /// chunks (step [`CALL`] only) and the counts.
    #[allow(clippy::too_many_lines)]
    ///
    /// With `keep` false the chunks are dropped as they are made (as the stream frees each
    /// chunk after appending it): kept, 2 000 calls' fresh output columns would cost a page
    /// fault each, which the scan never pays.
    fn pass(&self, level: u8, keep: bool) -> (Duration, Chunks, PassCounts) {
        use rizzdb_lsm::group::ChunkId;
        let columns = self.types.len();
        let dt = self.specs[self.slots[self.fk]].data_type;
        let bounds = self.range.i64_bounds(dt);
        let range = &self.range;
        let mut counts = PassCounts::default();
        let mut chunks: Chunks = Vec::new();
        // Below `CALL` the gathered rows go into one output allocated once and emptied at each
        // call's end (no per-call allocation; a growing output would be cache-cold).
        let mut whole_out = Out::new(&self.types, self.max.min(8_192));
        let mut call: Option<Out> = None;
        let mut examined = 0;
        let mut through = None;
        let t0 = Instant::now();
        for h in &self.runs {
            for (g, group) in h.groups().iter().enumerate() {
                counts.groups += 1;
                // Load (`try_skip`'s zone test, `load`'s meta clone) and the slot chunks
                // (`slot`: read, CRC, structural check; a fused check per chunk).
                let excluded = group
                    .zone(&self.specs, self.slots[self.fk])
                    .is_some_and(|z| !z.may_match(range));
                let meta = group.clone();
                assert!(
                    meta.dense() && !excluded,
                    "Q3's groups are dense, none skipped"
                );
                let read: Vec<Arc<rizzdb_lsm::group::CheckedChunk>> = self
                    .slots
                    .iter()
                    .map(|c| {
                        let id = ChunkId::Slot(u16::try_from(*c).expect("slot"));
                        h.chunk_for_scan_read(g, id, false).expect("chunk").0
                    })
                    .collect();
                let mut folds: Vec<Option<rizzdb_lsm::encoding::FusedCheck>> = read
                    .iter()
                    .map(|c| {
                        (c.slot().checked() == rizzdb_lsm::encoding::Checked::Structural)
                            .then(|| rizzdb_lsm::encoding::FusedCheck::new(c.slot()))
                    })
                    .collect();
                if level < SLICES {
                    std::hint::black_box((&read, &folds, &meta));
                    continue;
                }
                let n = meta.entries as usize;
                let mut p = 0;
                while p < n {
                    if examined == self.max {
                        counts.calls += 1;
                        if let Some(out) = call.take() {
                            let chunk = (
                                Batch {
                                    row_ids: out.row_ids,
                                    columns: out.columns,
                                },
                                through,
                            );
                            if keep {
                                chunks.push(chunk);
                            } else {
                                drop(std::hint::black_box(chunk));
                            }
                        }
                        std::hint::black_box(&whole_out);
                        whole_out.clear();
                        examined = 0;
                    }
                    if level >= CALL && call.is_none() {
                        call = Some(Out::new(&self.types, self.max.min(8_192)));
                    }
                    counts.slices += 1;
                    // `next_chunk`'s heads and holders, `slice`'s meta clone, `excludes`, the
                    // bulk slice's puts and positions.
                    let heads: Vec<Option<u64>> = vec![None, Some(meta.first_seq + p as u64)];
                    let holders: Vec<usize> =
                        (0..heads.len()).filter(|i| heads[*i] == heads[1]).collect();
                    let sm = meta.clone();
                    let skip = sm
                        .zone(&self.specs, self.slots[self.fk])
                        .is_some_and(|z| !z.may_match(range));
                    let q = p + (self.max - examined).min(n - p);
                    let puts: Vec<u32> =
                        (p..q).map(|x| u32::try_from(x).expect("≤ 2^20")).collect();
                    let positions: Vec<usize> = (p..q).collect();
                    std::hint::black_box((&holders, skip));
                    if level >= DECODE {
                        let vc = read[self.fk].slot();
                        let r = p..q;
                        // Item 27a/2 (lever L1): decode and test in one pass, the kept rows'
                        // values only (`emit_puts`'s bulk slice of a FOR slot without NULLs).
                        let lo_hi = bounds.expect("Q3's filter has raw bounds");
                        assert!(vc.selects_i64(), "`day` is FOR without NULLs");
                        let mut col = rizzdb_core::Column::empty(dt);
                        let mut kept = Vec::new();
                        vc.select_i64(
                            r.clone(),
                            lo_hi,
                            folds[self.fk].as_mut(),
                            &mut kept,
                            &mut col,
                        )
                        .expect("decode");
                        finish_fold(
                            &mut folds[self.fk],
                            vc,
                            &meta,
                            &self.specs,
                            self.slots[self.fk],
                        );
                        if level >= TEST {
                            if level >= GATHER {
                                let out = call.as_mut().unwrap_or(&mut whole_out);
                                self.gather(
                                    &read,
                                    &mut folds,
                                    &meta,
                                    &r,
                                    &puts,
                                    &positions,
                                    &col,
                                    kept,
                                    out,
                                    &mut counts,
                                );
                            } else {
                                std::hint::black_box(&kept);
                            }
                        }
                        std::hint::black_box(&col);
                    }
                    std::hint::black_box((&puts, &positions));
                    examined += q - p;
                    through = Some(RowId::new(meta.first_seq + q as u64 - 1));
                    p = q;
                }
                std::hint::black_box(&folds);
            }
        }
        if level >= SLICES {
            counts.calls += 1;
            if let Some(out) = call.take() {
                chunks.push((
                    Batch {
                        row_ids: out.row_ids,
                        columns: out.columns,
                    },
                    through,
                ));
            }
        }
        let d = t0.elapsed();
        std::hint::black_box(&whole_out);
        assert!(columns == whole_out.columns.len());
        (d, chunks, counts)
    }

    /// Steps 2–4 of `emit_puts` for one bulk slice `r` (puts = positions = `r`) with the
    /// filter's kept values `col` and `kept` (indices into the slice; item 27a/2).
    #[allow(clippy::too_many_arguments)]
    fn gather(
        &self,
        read: &[Arc<rizzdb_lsm::group::CheckedChunk>],
        folds: &mut [Option<rizzdb_lsm::encoding::FusedCheck>],
        meta: &rizzdb_lsm::group::GroupMeta,
        r: &std::ops::Range<usize>,
        puts: &[u32],
        positions: &[usize],
        col: &rizzdb_core::Column,
        kept: Vec<usize>,
        out: &mut Out,
        counts: &mut PassCounts,
    ) {
        let first = meta.first_seq;
        out.row_ids.extend(
            kept.iter()
                .map(|x| RowId::new(first + positions[*x] as u64)),
        );
        let k = kept.len();
        counts.kept += k as u64;
        let whole = k == r.len();
        let at_range: Vec<usize> = if whole {
            Vec::new()
        } else {
            kept.iter().map(|x| puts[*x] as usize - r.start).collect()
        };
        for c in 0..self.types.len() {
            if c == self.fk {
                // The kept rows' values from the filter step (item 27a/2).
                out.columns[c].append(col, 0..col.len());
                continue;
            }
            let vc = read[c].slot();
            if whole {
                vc.decode_range(r.clone(), &mut out.columns[c], folds[c].as_mut())
                    .expect("decode");
                finish_fold(&mut folds[c], vc, meta, &self.specs, self.slots[c]);
            } else if 8 * k >= r.len() {
                let mut d = rizzdb_core::Column::with_capacity(vc.spec().data_type, r.len());
                vc.decode_range(r.clone(), &mut d, folds[c].as_mut())
                    .expect("decode");
                finish_fold(&mut folds[c], vc, meta, &self.specs, self.slots[c]);
                let picked = d.gather(&at_range);
                out.columns[c].append(&picked, 0..picked.len());
            } else {
                let kept_puts: Vec<u32> = kept.iter().map(|x| puts[*x]).collect();
                vc.gather(&kept_puts, &mut out.columns[c]).expect("gather");
            }
        }
    }
}

/// `folded`'s completion: a fused check that has folded its chunk's every slot is finished
/// against the group's zone.
fn finish_fold(
    fold: &mut Option<rizzdb_lsm::encoding::FusedCheck>,
    vc: &rizzdb_lsm::encoding::ValueChunk,
    meta: &rizzdb_lsm::group::GroupMeta,
    specs: &[rizzdb_lsm::colblock::ColumnSpec],
    slot: usize,
) {
    if fold.as_ref().is_some_and(|f| f.complete(vc)) {
        let f = fold.take().expect("a fold");
        f.finish(vc, meta.zone(specs, slot)).expect("fused check");
    }
}

/// `batches` concatenated into one.
fn concat(batches: impl IntoIterator<Item = Batch>, types: &[rizzdb_core::DataType]) -> Batch {
    let mut out = Batch {
        row_ids: Vec::new(),
        columns: types
            .iter()
            .map(|t| rizzdb_core::Column::empty(*t))
            .collect(),
    };
    for b in batches {
        out.row_ids.extend_from_slice(&b.row_ids);
        for (dst, src) in out.columns.iter_mut().zip(&b.columns) {
            dst.append(src, 0..src.len());
        }
    }
    out
}

/// Phase 27 item 27a/1: Q3's step replicas ([`Q3Steps`]) on `engine` (its `work_batch`
/// default) and `wide` (`work_batch` 65 536), `reps` repetitions interleaved.
///
/// # Panics
///
/// On engine errors, or if the replica's chunks differ from the real scan's output.
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
pub fn q3_steps(engine: &Engine, wide: &Engine, reps: usize) -> Q3Steps {
    let tx = engine.begin_read_only();
    let wtx = wide.begin_read_only();
    let t = tx.table("order_lines").expect("order_lines");
    let def = tx.table_def(t).expect("def");
    let q3 = queries(crate::eshop::analytics_from_day())[2].clone();
    // The plan's columns and pushdown, as the executor asks the reader for them.
    let probe = Recorded {
        tx: &tx,
        batches: RefCell::new(Vec::new()),
        seen: RefCell::new(None),
    };
    rizzdb_query::execute(&probe, &q3).expect("Q3 over an empty replay");
    let (cols, filter) = probe.seen.take().expect("Q3 reads table columns");
    // The replica follows one range: Q3 filters one column.
    let [range] = <[ValueRange; 1]>::try_from(filter).expect("Q3 pushes one range down");
    let types: Vec<rizzdb_core::DataType> = cols
        .iter()
        .map(|c| def.columns[c.index()].data_type)
        .collect();
    let mut slots: Vec<usize> = cols.iter().map(|c| c.index()).collect();
    let fk = slots
        .iter()
        .position(|s| *s == range.column.index())
        .unwrap_or_else(|| {
            slots.push(range.column.index());
            slots.len() - 1
        });
    let mut runs = engine.lsm_row_runs(t).expect("row runs");
    runs.sort_by_key(|h| h.groups().first().map_or(0, |g| g.first_seq));
    for w in runs.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert!(
            a.groups().last().map_or(0, |g| g.last_seq)
                < b.groups().first().map_or(0, |g| g.first_seq),
            "one level of non-overlapping runs (a compacted table)"
        );
    }
    let specs = match runs.first().map(|h| h.format().clone()) {
        Some(rizzdb_lsm::colblock::BlockFormat::Columns(s)) => s,
        other => panic!("a column-primary row tree, not {other:?}"),
    };
    let replica = Q3Replica {
        runs,
        specs,
        slots,
        types: types.clone(),
        fk,
        range: range.clone(),
        max: rizzdb_txn::locks::WORK_BOUND,
    };
    let drain_q3 = |tx: &Txn<'_>| {
        let t0 = Instant::now();
        let batches: Vec<Batch> = tx
            .table_columns(t, &cols, std::slice::from_ref(&range))
            .expect("stream")
            .map(|b| b.expect("batch"))
            .collect();
        (batches, t0.elapsed())
    };
    // Warm, then check the replica against the real scan.
    let (real, _) = drain_q3(&tx);
    drop(drain_q3(&wtx));
    let (_, chunks, counts) = replica.pass(CALL, true);
    let lines: u64 = replica
        .runs
        .iter()
        .flat_map(|h| h.groups().iter().map(|g| u64::from(g.entries)))
        .sum();
    assert_eq!(
        concat(chunks.iter().map(|(b, _)| b.clone()), &types),
        concat(real.iter().cloned(), &types),
        "the replica's chunks are the real scan's rows"
    );
    let mut out = Q3Steps {
        lines,
        groups: counts.groups,
        slices: counts.slices,
        calls: counts.calls,
        kept: counts.kept,
        batches: real.len() as u64,
        ..Q3Steps::default()
    };
    let mut passes: [Vec<f64>; 6] = Default::default();
    let (mut stream, mut exec, mut q3_t, mut scan_t, mut wide_t) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..reps {
        for (k, level) in [CHUNKS, SLICES, DECODE, TEST, GATHER, CALL]
            .into_iter()
            .enumerate()
        {
            let (d, _, c) = replica.pass(level, false);
            if level == CALL {
                assert_eq!(c, counts, "every pass the same");
            }
            passes[k].push(ns(d));
        }
        let replay = chunks.clone();
        let t0 = Instant::now();
        let n: usize = rizzdb_txn::BatchStream::replay_through(&tx, t, &cols, replay)
            .expect("replay")
            .map(|b| b.expect("batch").row_ids.len())
            .sum();
        stream.push(ns(t0.elapsed()));
        assert_eq!(n as u64, out.kept, "the replay returns every kept row");
        let reader = Recorded {
            tx: &tx,
            batches: RefCell::new(real.clone()),
            seen: RefCell::new(None),
        };
        let t0 = Instant::now();
        std::hint::black_box(rizzdb_query::execute(&reader, &q3).expect("replayed Q3"));
        exec.push(ns(t0.elapsed()));
        scan_t.push(ns(drain_q3(&tx).1));
        wide_t.push(ns(drain_q3(&wtx).1));
        let t0 = Instant::now();
        std::hint::black_box(rizzdb_query::execute(&tx, &q3).expect("Q3"));
        q3_t.push(ns(t0.elapsed()));
    }
    out.passes_ms = passes.map(|v| median(v) / 1e6);
    out.steps_ms[0] = out.passes_ms[0];
    for k in 1..6 {
        out.steps_ms[k] = out.passes_ms[k] - out.passes_ms[k - 1];
    }
    out.steps_ms[6] = median(stream) / 1e6;
    out.steps_ms[7] = median(exec) / 1e6;
    out.sum_ms = out.steps_ms.iter().sum();
    out.q3_ms = median(q3_t) / 1e6;
    out.scan_ms = [median(scan_t) / 1e6, median(wide_t) / 1e6];
    let rows = lines as f64;
    let calls = |batch: f64| (rows / batch).ceil();
    out.per_call_measured =
        (out.scan_ms[0] - out.scan_ms[1]) * 1e6 / (calls(1_024.0) - calls(65_536.0));
    out
}
