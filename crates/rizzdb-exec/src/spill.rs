//! Disk spill primitives for blocking query operators (`ADR-0080`):
//!
//! - [`RunSorter`] / [`SortedRowIter`]: external merge sort with bounded fan-in K-way stable
//!   merging over VFS-backed [`SpillFile`]s.
//! - [`SpilledDistinctIter`]: recursive hash-partitioned `DISTINCT` / `UNION` deduplication with
//!   external sort-distinct fallback at max recursion depth.
//! - [`hash_key_values`] / [`partition_of`]: canonical `SqlSetKey` hashing shared by distinct,
//!   partitioned hash aggregate, and Grace hash join.

use rizzdb_core::FoldSet;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::hash::Hasher;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Column, DataType, Result, ResultBatch, SqlSetKey, Value};
use rizzdb_txn::{OwnedSpillReader, SpillFile};

use crate::select::cmp_order;
use crate::storage::Storage;

/// Number of hash partitions per spill pass for partitioned distinct, aggregate, and hash join.
pub(crate) const SPILL_PARTITIONS: usize = 32;

/// Maximum runs merged simultaneously in one K-way merge pass.
pub(crate) const MAX_MERGE_FANIN: usize = 16;

/// Maximum recursive hash re-partitioning depth before falling back to sort or nested-loop.
pub(crate) const MAX_PARTITION_DEPTH: usize = 4;

/// Per-partition write buffer size (4 KiB × 32 partitions = 128 KiB max transient buffer).
pub(crate) const PARTITION_WRITE_BUF: usize = 4 * 1024;

/// Target byte cap per streamed spill output batch so wide rows never materialize
/// `OUT_BATCH_ROWS` multi-MiB rows in a single batch (`ADR-0080`).
pub(crate) const OUT_BATCH_BYTES: usize = 256 * 1024;

/// Estimated heap bytes of one materialized `Vec<Value>` row.
#[inline]
pub(crate) fn row_bytes(row: &[Value]) -> usize {
    row.iter().map(value_bytes).sum::<usize>() + 24
}

/// Shared adaptive byte-budgeted chunk controller for streaming Stage-2 / late-materialization
/// operators (`ADR-0080`).
///
/// Sizes each fetch/probe chunk from the maximum observed row width and `rc.remaining_bytes()`,
/// clamping even on empty filtered chunks and halving down to 1 row on speculative
/// `MemoryBudgetExceeded`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdaptiveChunker {
    chunk_size: usize,
    max_chunk: usize,
    target_batch_bytes: usize,
    observed_row_bytes: usize,
}

impl AdaptiveChunker {
    /// Creates a new chunker starting conservatively at `initial.min(max_chunk).max(1)` when
    /// `rc.metered()`, or `max_chunk.max(1)` when unmetered.
    #[must_use]
    pub(crate) fn new(
        initial: usize,
        max_chunk: usize,
        target_batch_bytes: usize,
        rc: &dyn Resources,
    ) -> Self {
        let max_chunk = max_chunk.max(1);
        let mut this = Self {
            chunk_size: if rc.metered() {
                initial.clamp(1, max_chunk)
            } else {
                max_chunk
            },
            max_chunk,
            target_batch_bytes: target_batch_bytes.max(4096),
            observed_row_bytes: 0,
        };
        if rc.metered() {
            this.chunk_size = this.compute_cap(rc.remaining_bytes()).min(this.chunk_size);
        }
        this
    }

    /// Current row count to attempt in the next chunk (always `>= 1`).
    #[inline]
    #[must_use]
    pub(crate) fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Mutable access to the peak observed row width in bytes (for callers that also observe
    /// wide rows rejected by a filter).
    #[inline]
    pub(crate) fn observed_row_bytes_mut(&mut self) -> &mut usize {
        &mut self.observed_row_bytes
    }

    fn compute_cap(&self, remaining: Option<usize>) -> usize {
        let row_est = self.observed_row_bytes.max(256);
        let mut cap = self
            .target_batch_bytes
            .checked_div(row_est)
            .unwrap_or(self.max_chunk)
            .clamp(1, self.max_chunk);
        if let Some(rem) = remaining {
            let mem_cap = (rem / 4) / row_est;
            cap = cap.min(mem_cap.max(1));
        }
        cap.max(1)
    }

    /// Records a successfully materialized chunk of `rows` rows totalling `bytes` and adjusts
    /// the next chunk size (growing at most 2× per step up to the budget cap).
    pub(crate) fn observe_batch(&mut self, rows: usize, bytes: usize, rc: &dyn Resources) {
        let avg = bytes / rows.max(1);
        self.observed_row_bytes = self.observed_row_bytes.max(avg);
        if rc.metered() {
            let cap = self.compute_cap(rc.remaining_bytes());
            self.chunk_size = self.chunk_size.saturating_mul(2).min(cap).max(1);
        }
    }

    /// Recomputes the chunk size after a chunk that produced zero surviving rows (clamping if
    /// `observed_row_bytes` grew from wide filtered-out rows).
    pub(crate) fn observe_empty(&mut self, rc: &dyn Resources) {
        if rc.metered() {
            let cap = self.compute_cap(rc.remaining_bytes());
            self.chunk_size = self.chunk_size.saturating_mul(2).min(cap).max(1);
        }
    }

    /// Halves the chunk size after a speculative `MemoryBudgetExceeded` on an `attempted`-row
    /// chunk. Returns `true` if a smaller retry is possible (`attempted > 1`).
    pub(crate) fn halve_on_oom(&mut self, attempted: usize) -> bool {
        if attempted <= 1 {
            return false;
        }
        self.chunk_size = (attempted / 2).max(1);
        true
    }
}

/// Where a hash-join operator reads its probe batches from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeSource {
    /// Live upstream table/index/operator scan (must preserve `scan_batch_headroom()`).
    UpstreamScan,
    /// Local partition `SpillFile` read in bounded chunks (`initial_rem` was free before build).
    SpillPartition { initial_rem: Option<usize> },
}

/// Whether enough `QueryMemoryPool` headroom remains after loading a hash-join build side for
/// probing and output batch construction without tripping `MemoryBudgetExceeded`.
pub(crate) fn has_probe_headroom(rc: &dyn Resources, source: ProbeSource) -> bool {
    let Some(rem) = rc.remaining_bytes() else {
        return true;
    };
    let need = match source {
        ProbeSource::UpstreamScan => rc
            .scan_batch_headroom()
            .max(OUT_BATCH_BYTES)
            .saturating_add(8192),
        ProbeSource::SpillPartition { initial_rem } => initial_rem
            .map_or(OUT_BATCH_BYTES, |avail| (avail / 2).min(OUT_BATCH_BYTES))
            .max(1),
    };
    rem >= need
}

/// Minimum free `QueryMemoryPool` headroom a spilling [`RunSorter`] must preserve between
/// upstream batches so the next upstream scan or projection batch fits without tripping
/// `MemoryBudgetExceeded`.
#[inline]
pub(crate) fn sort_upstream_headroom(max_batch_bytes: usize, rc: &dyn Resources) -> usize {
    max_batch_bytes
        .saturating_mul(3)
        .max(rc.scan_batch_headroom().saturating_mul(2))
        .saturating_add(64 * 1024)
}

/// Single-authority metered columnar output batch builder (`ADR-0080`).
///
/// Enforces `OUT_BATCH_ROWS`, `OUT_BATCH_BYTES`, soft-flushing when `QueryMemoryPool` headroom is
/// tight, hard reservation for the first row (preventing pool bypass), and upstream-pull headroom
/// gating (`can_pull_upstream`) so a streaming operator never holds a partial output batch across
/// a new upstream scan that would overflow the query pool.
pub(crate) struct MeteredBatchBuilder<'a> {
    cols: Box<[Column]>,
    held: Reservation<'a>,
    rc: &'a dyn Resources,
    count: usize,
    batch_bytes: usize,
    slot_spine_bytes: usize,
    max_rows: usize,
    max_bytes: usize,
}

impl<'a> MeteredBatchBuilder<'a> {
    pub(crate) fn new(types: &[DataType], rc: &'a dyn Resources) -> Self {
        let cols = types
            .iter()
            .map(|t| Column::with_capacity(*t, 16))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            cols,
            held: Reservation::new(rc),
            rc,
            count: 0,
            batch_bytes: 0,
            slot_spine_bytes: types.len().saturating_mul(16).max(16),
            max_rows: crate::select::OUT_BATCH_ROWS,
            max_bytes: OUT_BATCH_BYTES,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.count >= self.max_rows || (self.count > 0 && self.batch_bytes >= self.max_bytes)
    }

    /// Whether it is safe to pull a new upstream batch while holding this partial output batch.
    /// Always `true` when empty; when non-empty, requires headroom for at least one upstream
    /// scan batch so caller flushes the partial batch first instead of stacking two live batches.
    #[inline]
    pub(crate) fn can_pull_upstream(&self) -> bool {
        if self.count == 0 {
            return true;
        }
        if self.is_full() {
            return false;
        }
        let need = self
            .rc
            .scan_batch_headroom()
            .max(64 * 1024)
            .saturating_add(8192);
        !self.rc.remaining_bytes().is_some_and(|rem| rem < need)
    }

    /// Reserves `payload_bytes` (plus per-row column spine bytes) for the next row.
    ///
    /// Returns `Ok(false)` without mutating state when `len() > 0` and adding the row would
    /// exceed `OUT_BATCH_ROWS`, `OUT_BATCH_BYTES`, or remaining `QueryMemoryPool` headroom (the
    /// caller should flush via [`Self::finish`] and emit the row in the next batch). For the
    /// first row (`len() == 0`), performs a hard reservation so single oversized rows cannot
    /// bypass `QueryMemoryPool`.
    pub(crate) fn try_reserve(&mut self, payload_bytes: usize) -> Result<bool> {
        let total = self.slot_spine_bytes.saturating_add(payload_bytes);
        if self.count > 0 {
            if self.count >= self.max_rows
                || self.batch_bytes.saturating_add(total) > self.max_bytes
            {
                return Ok(false);
            }
            if !self.held.try_grow(total)? {
                return Ok(false);
            }
        } else {
            self.held.grow(total)?;
        }
        self.batch_bytes = self.batch_bytes.saturating_add(total);
        Ok(true)
    }

    /// Appends one complete row after a successful [`Self::try_reserve`].
    pub(crate) fn push_row(&mut self, row: &[Value]) -> Result<()> {
        for (c, v) in self.cols.iter_mut().zip(row) {
            c.try_push(v)
                .map_err(|e| rizzdb_core::Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                })?;
        }
        self.count += 1;
        Ok(())
    }

    /// Reserves `row_bytes(row)` and pushes `row` when budget and batch caps permit, returning
    /// `Ok(false)` without mutating state when a non-empty batch should flush first.
    pub(crate) fn try_push_row(&mut self, row: &[Value]) -> Result<bool> {
        if !self.try_reserve(row_bytes(row))? {
            return Ok(false);
        }
        self.push_row(row)?;
        Ok(true)
    }

    /// Appends a base slice plus indexed expanded values (used by `ProjectSet`) after a
    /// successful [`Self::try_reserve`].
    pub(crate) fn push_base_and_expanded(
        &mut self,
        base: &[Value],
        expanded: &[Vec<Value>],
        k: usize,
    ) -> Result<()> {
        let base_len = base.len();
        for (c, v) in self.cols[..base_len].iter_mut().zip(base) {
            c.try_push(v)
                .map_err(|e| rizzdb_core::Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                })?;
        }
        for (idx, exp) in expanded.iter().enumerate() {
            let v = exp.get(k).unwrap_or(&Value::Null);
            self.cols[base_len + idx].try_push(v).map_err(|e| {
                rizzdb_core::Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                }
            })?;
        }
        self.count += 1;
        Ok(())
    }

    pub(crate) fn finish(self) -> Option<ResultBatch> {
        if self.count == 0 {
            None
        } else {
            Some(ResultBatch::new(self.cols.into_vec()))
        }
    }
}

/// Canonical SQL hash of `vals` (using [`SqlSetKey`] so `-0.0 == 0.0`, `NaN == NaN`, and
/// `Decimal` scale normalization agree with `FoldSet<Vec<SqlSetKey>>`), keyed with `seed`.
pub(crate) fn hash_key_values(vals: &[Value], seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    SqlSetKey::hash_slice(vals, &mut h);
    h.finish()
}

/// Partition index in `0..partitions` for key `vals` at hash `seed`.
#[inline]
pub(crate) fn partition_of(vals: &[Value], seed: (u64, u64), partitions: usize) -> usize {
    (hash_key_values(vals, seed) as usize) % partitions
}

/// Compares two rows according to `sort`.
#[inline]
pub(crate) fn cmp_rows(a: &[Value], b: &[Value], sort: &[(usize, Order)]) -> Ordering {
    for (pos, order) in sort {
        let o = cmp_order(&a[*pos], &b[*pos], *order);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Packs `rows` (taking the first `types.len()` columns of each row) into a [`ResultBatch`].
pub(crate) fn rows_to_batch(rows: &[Vec<Value>], types: &[DataType]) -> ResultBatch {
    let mut cols: Vec<Column> = types
        .iter()
        .map(|t| Column::with_capacity(*t, rows.len()))
        .collect();
    for row in rows {
        for (c, v) in cols.iter_mut().zip(row) {
            c.push(v);
        }
    }
    ResultBatch::new(cols)
}

/// Creates `count` lazy partition spill files with bounded write buffers (`None` if storage does
/// not support spill).
pub(crate) fn create_partition_files(
    storage: &dyn Storage,
    count: usize,
) -> Option<Vec<SpillFile>> {
    let first = storage.create_spill_file()?;
    let mut out = Vec::with_capacity(count.min(256));
    out.push(first.with_buffer_limit(PARTITION_WRITE_BUF));
    for _ in 1..count {
        out.push(
            storage
                .create_spill_file()
                .expect("storage supports spill")
                .with_buffer_limit(PARTITION_WRITE_BUF),
        );
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// External merge sort (`RunSorter` / `SortedRowIter`)
// ---------------------------------------------------------------------------

/// Maximum `LIMIT + OFFSET` handled by the in-memory bounded Top-N heap before falling back to
/// external merge sort (keeps heap overhead small while still capping emitted rows).
const TOPN_HEAP_MAX_ROWS: usize = 65_536;

/// Heap element keeping input `seq` for deterministic tie-breaking identical to `Vec::sort_by`.
pub(crate) struct TopNEntry {
    row: Vec<Value>,
    seq: u64,
    bytes: usize,
}

/// Bounded max-heap holding the best `<= bound` rows seen so far (worst element at `heap[0]` for
/// O(1) boundary rejection before materializing full rows).
struct TopNState {
    bound: usize,
    heap: rizzdb_core::TrackedVec<TopNEntry>,
    heapified: bool,
    next_seq: u64,
}

#[inline]
fn top_n_worse(a: &TopNEntry, b: &TopNEntry, sort: &[(usize, Order)]) -> bool {
    match cmp_rows(&a.row, &b.row, sort) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => a.seq > b.seq,
    }
}

fn sift_down(heap: &mut [TopNEntry], mut idx: usize, sort: &[(usize, Order)]) {
    let len = heap.len();
    loop {
        let left = idx * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let worst = if right < len && top_n_worse(&heap[right], &heap[left], sort) {
            right
        } else {
            left
        };
        if top_n_worse(&heap[worst], &heap[idx], sort) {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
}

fn build_max_heap(heap: &mut [TopNEntry], sort: &[(usize, Order)]) {
    for i in (0..heap.len() / 2).rev() {
        sift_down(heap, i, sort);
    }
}

/// Compares row `row_idx` of `cols` against materialized `other` using only the sort key columns
/// so rejected rows avoid allocating `Vec<Value>` or cloning non-key payloads.
#[inline]
fn cmp_batch_row_to_vec(
    cols: &[Column],
    row_idx: usize,
    other: &[Value],
    sort: &[(usize, Order)],
) -> Ordering {
    for (pos, order) in sort {
        let v = cols[*pos].get(row_idx);
        let o = cmp_order(&v, &other[*pos], *order);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Accumulates rows in memory up to the statement budget (or a bounded `O(bound)` Top-N heap when
/// `bound` is finite and fits in RAM), flushing sorted runs to [`SpillFile`]s when `try_grow`
/// refuses, then produces a stable [`SortedRowIter`] via multi-pass K-way merge.
pub(crate) struct RunSorter<'a> {
    sort: Vec<(usize, Order)>,
    bound: Option<usize>,
    top_n: Option<TopNState>,
    mem: rizzdb_core::TrackedVec<Vec<Value>>,
    runs: Vec<SpillFile>,
    max_row_bytes: usize,
    held: Reservation<'a>,
    rc: &'a dyn Resources,
    storage: &'a dyn Storage,
}

impl<'a> RunSorter<'a> {
    /// Creates an empty unbounded run sorter ordered by `sort`.
    pub(crate) fn new(
        sort: Vec<(usize, Order)>,
        rc: &'a dyn Resources,
        storage: &'a dyn Storage,
    ) -> Self {
        Self::new_bounded(sort, None, rc, storage)
    }

    /// Creates a run sorter ordered by `sort` that only needs to retain the leading `bound` rows
    /// when `bound` is `Some(k)`.
    pub(crate) fn new_bounded(
        sort: Vec<(usize, Order)>,
        bound: Option<usize>,
        rc: &'a dyn Resources,
        storage: &'a dyn Storage,
    ) -> Self {
        let res = rc.tracked_resources();
        let top_n = match bound {
            Some(k) if k > 0 && k <= TOPN_HEAP_MAX_ROWS => Some(TopNState {
                bound: k,
                heap: rizzdb_core::TrackedVec::new_query(res.clone()),
                heapified: false,
                next_seq: 0,
            }),
            _ => None,
        };
        Self {
            sort,
            bound,
            top_n,
            mem: rizzdb_core::TrackedVec::new_query(res),
            runs: Vec::new(),
            max_row_bytes: 0,
            held: Reservation::new(rc),
            rc,
            storage,
        }
    }

    /// Pushes every row of `batch`, rejecting rows worse than the Top-N heap root using only
    /// sort-key columns before materializing `Vec<Value>`.
    pub(crate) fn push_batch(&mut self, batch: &ResultBatch) -> Result<()> {
        if self.bound == Some(0) || batch.is_empty() {
            return Ok(());
        }
        self.rc.check_cancel()?;
        let cols = batch.columns();
        for i in 0..batch.len() {
            if let Some(top) = &mut self.top_n
                && top.heap.len() == top.bound
            {
                if !top.heapified {
                    build_max_heap(&mut top.heap, &self.sort);
                    top.heapified = true;
                }
                // Incoming rows always have a larger `seq` than `heap[0]`, so equal sort keys
                // never displace the earlier row in a stable sort.
                if cmp_batch_row_to_vec(cols, i, &top.heap[0].row, &self.sort) != Ordering::Less {
                    top.next_seq = top.next_seq.wrapping_add(1);
                    continue;
                }
            }
            let row: Vec<Value> = cols.iter().map(|c| c.get(i)).collect();
            self.push(row)?;
        }
        Ok(())
    }

    /// Transitions an active Top-N heap into an external spilled run when even `bound` wide rows
    /// exceed the available memory budget, writing directly from the heap without allocating a
    /// second in-memory spine.
    fn spill_top_n(&mut self) -> Result<()> {
        let Some(mut top) = self.top_n.take() else {
            return Ok(());
        };
        if top.heap.is_empty() {
            self.held.clear();
            return Ok(());
        }
        self.rc.check_cancel()?;
        let sort = &self.sort;
        top.heap
            .sort_by(|a, b| cmp_rows(&a.row, &b.row, sort).then_with(|| a.seq.cmp(&b.seq)));
        let mut sf = self.new_run_file();
        for entry in top.heap.iter() {
            sf.append_row(&entry.row)?;
        }
        sf.finish_write()?;
        self.runs.push(sf);
        drop(top);
        self.held.clear();
        Ok(())
    }

    /// Pushes one row, maintaining the bounded Top-N heap when active or spilling the current
    /// buffered run to disk if the memory reservation or `TrackedVec` spine refuses.
    pub(crate) fn push(&mut self, row: Vec<Value>) -> Result<()> {
        if self.bound == Some(0) {
            return Ok(());
        }
        if self.top_n.is_some() {
            return self.push_top_n(row);
        }
        // `self.mem` (`TrackedVec<Vec<Value>>`) accounts the outer `Vec<Value>` spine directly;
        // `self.held` tracks the inner row payload bytes so there is no double-counting.
        let payload_bytes: usize = row.iter().map(value_bytes).sum();
        self.max_row_bytes = self.max_row_bytes.max(row_bytes(&row));
        if self.mem.try_reserve_or_full(1)? && self.held.try_grow(payload_bytes)? {
            self.mem.try_push(row)?;
            return Ok(());
        }
        if !self.mem.is_empty() && self.storage.create_spill_file().is_some() {
            self.flush_run()?;
            // Now reserve for this row in the fresh buffer; if a single row exceeds the entire
            // budget, `grow` / `try_push` reports `MemoryBudgetExceeded`.
            self.mem.try_reserve(1)?;
            self.held.grow(payload_bytes)?;
            self.mem.try_push(row)?;
            return Ok(());
        }
        // Unspillable storage or even the very first row does not fit in the budget.
        self.mem.try_reserve(1)?;
        self.held.grow(payload_bytes)?;
        self.mem.try_push(row)?;
        Ok(())
    }

    fn push_top_n(&mut self, row: Vec<Value>) -> Result<()> {
        let payload_bytes: usize = row.iter().map(value_bytes).sum();
        self.max_row_bytes = self.max_row_bytes.max(row_bytes(&row));
        let needs_spill = {
            let top = self.top_n.as_mut().expect("top_n checked");
            let seq = top.next_seq;
            top.next_seq = top.next_seq.wrapping_add(1);
            if top.heap.len() < top.bound {
                if top.heap.try_reserve_or_full(1)? && self.held.try_grow(payload_bytes)? {
                    top.heap.try_push(TopNEntry {
                        row,
                        seq,
                        bytes: payload_bytes,
                    })?;
                    return Ok(());
                }
                true
            } else {
                if !top.heapified {
                    build_max_heap(&mut top.heap, &self.sort);
                    top.heapified = true;
                }
                if cmp_rows(&row, &top.heap[0].row, &self.sort) != Ordering::Less {
                    return Ok(());
                }
                let old_bytes = top.heap[0].bytes;
                if payload_bytes <= old_bytes {
                    self.held.shrink(old_bytes - payload_bytes);
                    top.heap[0] = TopNEntry {
                        row,
                        seq,
                        bytes: payload_bytes,
                    };
                    sift_down(&mut top.heap, 0, &self.sort);
                    return Ok(());
                }
                let delta = payload_bytes - old_bytes;
                if self.held.try_grow(delta)? {
                    top.heap[0] = TopNEntry {
                        row,
                        seq,
                        bytes: payload_bytes,
                    };
                    sift_down(&mut top.heap, 0, &self.sort);
                    return Ok(());
                }
                true
            }
        };
        if needs_spill {
            if self.storage.create_spill_file().is_some()
                && self.top_n.as_ref().is_some_and(|t| !t.heap.is_empty())
            {
                self.spill_top_n()?;
                return self.push(row);
            }
            // Unspillable storage or single row larger than budget: surface MemoryBudgetExceeded.
            let top = self.top_n.as_mut().expect("top_n checked");
            if top.heap.len() < top.bound {
                top.heap.try_reserve(1)?;
                self.held.grow(payload_bytes)?;
                let seq = top.next_seq.wrapping_sub(1);
                top.heap.try_push(TopNEntry {
                    row,
                    seq,
                    bytes: payload_bytes,
                })?;
            } else {
                let delta = payload_bytes.saturating_sub(top.heap[0].bytes);
                self.held.grow(delta)?;
                let seq = top.next_seq.wrapping_sub(1);
                top.heap[0] = TopNEntry {
                    row,
                    seq,
                    bytes: payload_bytes,
                };
                sift_down(&mut top.heap, 0, &self.sort);
            }
        }
        Ok(())
    }

    /// Flushes the buffered run to disk if remaining statement memory is below `bytes`, leaving
    /// headroom so the next upstream scan batch does not trip `MemoryBudgetExceeded`.
    pub(crate) fn ensure_headroom(&mut self, bytes: usize) -> Result<()> {
        if bytes == 0 || self.storage.create_spill_file().is_none() {
            return Ok(());
        }
        if !self.rc.remaining_bytes().is_some_and(|rem| rem < bytes) {
            return Ok(());
        }
        if !self.mem.is_empty() {
            self.flush_run()?;
        } else if let Some(t) = self.top_n.as_ref()
            && !t.heap.is_empty()
            && self.held.bytes().saturating_add(
                t.heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TopNEntry>()),
            ) > 64 * 1024
        {
            self.spill_top_n()?;
        }
        Ok(())
    }

    fn new_run_file(&self) -> SpillFile {
        let sf = self
            .storage
            .create_spill_file()
            .expect("spill support checked");
        if self.max_row_bytes > PARTITION_WRITE_BUF {
            sf.with_buffer_limit(PARTITION_WRITE_BUF)
        } else {
            sf
        }
    }

    fn flush_run(&mut self) -> Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        self.rc.check_cancel()?;
        let sort = &self.sort;
        self.mem.sort_by(|a, b| cmp_rows(a, b, sort));
        if let Some(k) = self.bound
            && self.mem.len() > k
        {
            self.mem.truncate(k);
        }
        let mut sf = self.new_run_file();
        for row in self.mem.iter() {
            sf.append_row(row)?;
        }
        sf.finish_write()?;
        self.runs.push(sf);
        self.mem.clear();
        self.mem.shrink_to(0);
        self.held.clear();
        Ok(())
    }

    /// Flushes any buffered in-memory run or Top-N heap to disk without opening merge readers,
    /// leaving zero query memory reserved until [`Self::finish`] is called.
    pub(crate) fn spill_to_disk(&mut self) -> Result<()> {
        self.rc.check_cancel()?;
        if self.bound == Some(0) {
            self.held.clear();
            return Ok(());
        }
        if self.top_n.is_some() {
            self.spill_top_n()?;
        }
        self.flush_run()?;
        Ok(())
    }

    /// Like [`Self::finish`], always flushing to disk so the returned iterator holds zero query
    /// reservation bytes while subsequent sorters run sequentially.
    pub(crate) fn finish_on_disk(mut self) -> Result<SortedRowIter<'a>> {
        self.spill_to_disk()?;
        self.finish()
    }

    /// Finishes sorting and returns a streaming iterator of rows in stable sort order.
    pub(crate) fn finish(mut self) -> Result<SortedRowIter<'a>> {
        self.rc.check_cancel()?;
        if self.bound == Some(0) {
            return Ok(SortedRowIter::InMemory {
                rows: rizzdb_core::TrackedVec::new_query(self.rc.tracked_resources()),
                pos: 0,
                rc: self.rc,
                held: self.held,
            });
        }
        if let Some(mut top) = self.top_n.take() {
            let sort = &self.sort;
            top.heap
                .sort_by(|a, b| cmp_rows(&a.row, &b.row, sort).then_with(|| a.seq.cmp(&b.seq)));
            return Ok(SortedRowIter::TopN {
                entries: top.heap,
                pos: 0,
                rc: self.rc,
                held: self.held,
            });
        }
        if self.runs.is_empty() {
            let sort = &self.sort;
            self.mem.sort_by(|a, b| cmp_rows(a, b, sort));
            if let Some(k) = self.bound
                && self.mem.len() > k
            {
                let dropped_bytes: usize = self.mem[k..]
                    .iter()
                    .flat_map(|r| r.iter())
                    .map(value_bytes)
                    .fold(0usize, usize::saturating_add);
                self.mem.truncate(k);
                self.held.shrink(dropped_bytes);
            }
            return Ok(SortedRowIter::InMemory {
                rows: self.mem,
                pos: 0,
                rc: self.rc,
                held: self.held,
            });
        }
        self.flush_run()?;

        // Bound merge fan-in by remaining query memory and row width so wide rows never hold
        // `MAX_MERGE_FANIN` multi-MiB rows simultaneously in the merge heap and chunk decoders.
        let fanin = match self.rc.remaining_bytes() {
            Some(rem) => {
                let per_run = self.max_row_bytes.saturating_mul(2).max(64 * 1024);
                (rem / 2 / per_run).clamp(2, MAX_MERGE_FANIN)
            }
            None => MAX_MERGE_FANIN,
        };

        // Multi-pass bounded fan-in merge until at most `fanin` runs remain.
        let mut runs = std::mem::take(&mut self.runs);
        while runs.len() > fanin {
            let mut next_runs = Vec::with_capacity(runs.len().div_ceil(fanin).min(runs.len()));
            let mut it = runs.into_iter();
            loop {
                let group: Vec<SpillFile> = it.by_ref().take(fanin).collect();
                if group.is_empty() {
                    break;
                }
                if group.len() == 1 {
                    next_runs.extend(group);
                    continue;
                }
                let mut merged = self.new_run_file();
                let mut iter = KWayMerge::new(group, self.sort.clone(), self.rc)?;
                let mut written = 0usize;
                while let Some(row) = iter.next_row()? {
                    merged.append_row(&row)?;
                    written += 1;
                    if self.bound.is_some_and(|k| written >= k) {
                        break;
                    }
                }
                merged.finish_write()?;
                next_runs.push(merged);
            }
            runs = next_runs;
        }

        let merge = KWayMerge::new(runs, self.sort, self.rc)?;
        Ok(SortedRowIter::Merged {
            merge: Box::new(merge),
            left: self.bound,
        })
    }
}

/// Streaming iterator of rows in stable sort order (either in-memory or K-way merged from disk).
pub(crate) enum SortedRowIter<'a> {
    InMemory {
        rows: rizzdb_core::TrackedVec<Vec<Value>>,
        pos: usize,
        rc: &'a dyn Resources,
        held: Reservation<'a>,
    },
    TopN {
        entries: rizzdb_core::TrackedVec<TopNEntry>,
        pos: usize,
        rc: &'a dyn Resources,
        held: Reservation<'a>,
    },
    Merged {
        merge: Box<KWayMerge<'a>>,
        left: Option<usize>,
    },
}

impl Iterator for SortedRowIter<'_> {
    type Item = Result<Vec<Value>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::InMemory {
                rows,
                pos,
                rc,
                held,
            } => {
                if *pos >= rows.len() {
                    return None;
                }
                if (*pos & 0x3f) == 0
                    && let Err(e) = rc.check_cancel()
                {
                    *pos = rows.len();
                    return Some(Err(e));
                }
                let row = std::mem::take(&mut rows[*pos]);
                let payload_bytes: usize = row
                    .iter()
                    .map(value_bytes)
                    .fold(0usize, usize::saturating_add);
                held.shrink(payload_bytes);
                *pos += 1;
                Some(Ok(row))
            }
            Self::TopN {
                entries,
                pos,
                rc,
                held,
            } => {
                if *pos >= entries.len() {
                    return None;
                }
                if (*pos & 0x3f) == 0
                    && let Err(e) = rc.check_cancel()
                {
                    *pos = entries.len();
                    return Some(Err(e));
                }
                let entry_bytes = entries[*pos].bytes;
                entries[*pos].bytes = 0;
                let row = std::mem::take(&mut entries[*pos].row);
                held.shrink(entry_bytes);
                *pos += 1;
                Some(Ok(row))
            }
            Self::Merged { merge, left } => {
                if *left == Some(0) {
                    return None;
                }
                let item = merge.next_row().transpose();
                if let (Some(Ok(_)), Some(rem)) = (&item, left.as_mut()) {
                    *rem = rem.saturating_sub(1);
                }
                item
            }
        }
    }
}

/// Stable K-way min-heap merge over finalized sorted [`SpillFile`]s.
pub(crate) struct KWayMerge<'a> {
    readers: Vec<OwnedSpillReader>,
    heap: BinaryHeap<MergeEntry>,
    sort: std::sync::Arc<[(usize, Order)]>,
    rc: &'a dyn Resources,
    emitted: u64,
}

struct MergeEntry {
    row: Vec<Value>,
    run_idx: usize,
    sort: std::sync::Arc<[(usize, Order)]>,
}

impl PartialEq for MergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.run_idx == other.run_idx
            && cmp_rows(&self.row, &other.row, &self.sort) == Ordering::Equal
    }
}

impl Eq for MergeEntry {}

impl PartialOrd for MergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MergeEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so `BinaryHeap` pops the smallest row (and lowest `run_idx` on ties
        // for stability).
        cmp_rows(&other.row, &self.row, &self.sort).then_with(|| other.run_idx.cmp(&self.run_idx))
    }
}

impl<'a> KWayMerge<'a> {
    fn new(runs: Vec<SpillFile>, sort: Vec<(usize, Order)>, rc: &'a dyn Resources) -> Result<Self> {
        let sort: std::sync::Arc<[(usize, Order)]> = sort.into();
        let mut readers = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len());
        for (run_idx, sf) in runs.into_iter().enumerate() {
            let mut r = sf.into_reader()?;
            if let Some(row) = r.next_row()? {
                heap.push(MergeEntry {
                    row,
                    run_idx,
                    sort: std::sync::Arc::clone(&sort),
                });
            }
            readers.push(r);
        }
        Ok(Self {
            readers,
            heap,
            sort,
            rc,
            emitted: 0,
        })
    }

    fn next_row(&mut self) -> Result<Option<Vec<Value>>> {
        if self.emitted.is_multiple_of(256) {
            self.rc.check_cancel()?;
        }
        let Some(entry) = self.heap.pop() else {
            return Ok(None);
        };
        let run_idx = entry.run_idx;
        if let Some(next_row) = self.readers[run_idx].next_row()? {
            self.heap.push(MergeEntry {
                row: next_row,
                run_idx,
                sort: std::sync::Arc::clone(&self.sort),
            });
        }
        self.emitted += 1;
        Ok(Some(entry.row))
    }
}

// ---------------------------------------------------------------------------
// Spilling hash-partitioned `DISTINCT` / `UNION` (`SpilledDistinctIter`)
// ---------------------------------------------------------------------------

/// Encodes a tagged distinct record into `sf`: `[Bool(already_emitted), cols...]`.
fn write_distinct_record(sf: &mut SpillFile, emitted: bool, cols: &[Value]) -> Result<()> {
    let mut rec = Vec::with_capacity(cols.len() + 1);
    rec.push(Value::Bool(emitted));
    rec.extend_from_slice(cols);
    sf.append_row(&rec)
}

/// Active work item for [`SpilledDistinctIter`].
enum DistinctPart<'a> {
    /// Streaming rows from one hash partition while inserting into an in-memory `FoldSet`.
    Hash {
        reader: OwnedSpillReader,
        seen: FoldSet<Vec<SqlSetKey>>,
        held: Reservation<'a>,
        depth: usize,
    },
    /// Max-depth external sort-distinct fallback over one partition (`O(1)` RAM).
    Sorted {
        rows: SortedRowIter<'a>,
        last_key: Option<Vec<SqlSetKey>>,
    },
}

/// Streaming iterator finishing a `SELECT DISTINCT` or `UNION` deduplication after spilling to
/// disk (`ADR-0080`).
///
/// Each partition file contains all `already_emitted = true` keys first (from earlier in-memory
/// emission) followed by candidate rows (`already_emitted = false`). Partitions are processed
/// lazily one at a time, recursively re-partitioned on overflow, and fall back to external
/// sort-distinct at [`MAX_PARTITION_DEPTH`].
pub(crate) struct SpilledDistinctIter<'a> {
    visible: usize,
    types: Vec<DataType>,
    pending: Vec<(SpillFile, usize)>,
    current: Option<DistinctPart<'a>>,
    pending_out: Option<Vec<Value>>,
    rc: &'a dyn Resources,
    storage: &'a dyn Storage,
}

impl<'a> SpilledDistinctIter<'a> {
    /// Partitions `emitted_keys` (already yielded in memory), `buffered_rows` (rows from the
    /// triggering batch that have not yet been emitted), and all remaining batches from
    /// `remaining` into `SPILL_PARTITIONS` spill files.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        visible: usize,
        types: Vec<DataType>,
        emitted_keys: FoldSet<Vec<SqlSetKey>>,
        buffered_batch: Option<(&ResultBatch, usize)>,
        remaining: &mut dyn Iterator<Item = Result<ResultBatch>>,
        rc: &'a dyn Resources,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let seed = rc.hash_seed();
        let mut parts = create_partition_files(storage, SPILL_PARTITIONS)
            .expect("spill support checked by caller");

        // 1. Write all already-emitted keys first so every partition sees them before candidates.
        for (i, key) in emitted_keys.into_iter().enumerate() {
            if (i & 0x3f) == 0 {
                rc.check_cancel()?;
            }
            let vals: Vec<Value> = key.into_iter().map(|k| k.0).collect();
            let p = partition_of(&vals, seed, SPILL_PARTITIONS);
            write_distinct_record(&mut parts[p], true, &vals)?;
        }

        // 2. Write remaining rows from the triggering batch directly without staging a full Vec.
        if let Some((batch, start_row)) = buffered_batch {
            for r in start_row..batch.len() {
                if (r & 0x3f) == 0 {
                    rc.check_cancel()?;
                }
                let row: Vec<Value> = batch.columns().iter().map(|c| c.get(r)).collect();
                let p = partition_of(&row[..visible], seed, SPILL_PARTITIONS);
                write_distinct_record(&mut parts[p], false, &row)?;
            }
        }

        // 3. Drain remaining input batches into partitions.
        for batch in remaining {
            rc.check_cancel()?;
            let batch = batch?;
            for i in 0..batch.len() {
                let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                let p = partition_of(&row[..visible], seed, SPILL_PARTITIONS);
                write_distinct_record(&mut parts[p], false, &row)?;
            }
        }

        let mut pending = Vec::new();
        for mut sf in parts {
            sf.finish_write()?;
            if !sf.is_empty() {
                pending.push((sf, 1));
            }
        }
        // Reverse so `pop()` visits partition 0 first.
        pending.reverse();

        Ok(Self {
            visible,
            types,
            pending,
            current: None,
            pending_out: None,
            rc,
            storage,
        })
    }

    fn open_next_partition(&mut self) -> Result<bool> {
        let Some((sf, depth)) = self.pending.pop() else {
            return Ok(false);
        };
        let reader = sf.into_reader()?;
        self.current = Some(DistinctPart::Hash {
            reader,
            seen: FoldSet::with_seed(self.rc.hash_seed()),
            held: Reservation::new(self.rc),
            depth,
        });
        Ok(true)
    }

    /// Re-partitions an overflowing hash partition into sub-partitions (or falls back to
    /// external sort-distinct at `MAX_PARTITION_DEPTH`), keeping `held` alive until `seen` is
    /// drained and dropped so peak RSS never doubles during the transition (`ADR-0080`).
    fn repartition_current(
        &mut self,
        seen: FoldSet<Vec<SqlSetKey>>,
        mut reader: OwnedSpillReader,
        held: Reservation<'a>,
        trigger_emitted: bool,
        trigger_row: Vec<Value>,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_PARTITION_DEPTH {
            // Stage `seen`, `trigger_row`, and the unread tail of `reader` to a temporary spill
            // file first so `seen` and `held` are completely freed BEFORE `RunSorter` reserves
            // memory (eliminating the ~2x RSS spike of keeping `seen` live alongside `RunSorter`).
            let mut staged = self
                .storage
                .create_spill_file()
                .expect("spill support checked");
            for (i, key) in seen.into_iter().enumerate() {
                if (i & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                let vals: Vec<Value> = key.into_iter().map(|k| k.0).collect();
                write_distinct_record(&mut staged, true, &vals)?;
            }
            // `seen` was moved into `into_iter()` and is now dropped; release its reservation
            // before reading/sorting so `RunSorter` gets the full budget.
            drop(held);
            write_distinct_record(&mut staged, trigger_emitted, &trigger_row)?;
            let mut n = 0usize;
            while let Some(rec) = reader.next_row()? {
                if (n & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                n += 1;
                staged.append_row(&rec)?;
            }
            drop(reader);
            staged.finish_write()?;

            // Sort by key columns ascending, then `already_emitted` DESC (`true` before `false`,
            // so `Value::Bool(true) > Value::Bool(false)` -> `Order::Desc` places already-emitted
            // keys before candidates for identical keys!).
            let mut sort: Vec<(usize, Order)> =
                (1..=self.visible).map(|pos| (pos, Order::Asc)).collect();
            sort.push((0, Order::Desc));
            let mut sorter = RunSorter::new(sort, self.rc, self.storage);
            let mut staged_reader = staged.into_reader()?;
            let mut pushed = 0usize;
            while let Some(rec) = staged_reader.next_row()? {
                if (pushed & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                pushed += 1;
                sorter.push(rec)?;
            }
            drop(staged_reader);
            let rows = sorter.finish()?;
            self.current = Some(DistinctPart::Sorted {
                rows,
                last_key: None,
            });
            return Ok(());
        }

        let seed = rizzdb_core::derive_stmt_seed(self.rc.hash_seed(), depth as u64);
        let mut parts =
            create_partition_files(self.storage, SPILL_PARTITIONS).expect("spill support checked");
        for (i, key) in seen.into_iter().enumerate() {
            if (i & 0x3f) == 0 {
                self.rc.check_cancel()?;
            }
            let vals: Vec<Value> = key.into_iter().map(|k| k.0).collect();
            let p = partition_of(&vals, seed, SPILL_PARTITIONS);
            write_distinct_record(&mut parts[p], true, &vals)?;
        }
        // `seen` is now drained and dropped; release its reservation.
        drop(held);
        let p_trig = partition_of(&trigger_row[..self.visible], seed, SPILL_PARTITIONS);
        write_distinct_record(&mut parts[p_trig], trigger_emitted, &trigger_row)?;
        let mut n = 0usize;
        while let Some(rec) = reader.next_row()? {
            if (n & 0x3f) == 0 {
                self.rc.check_cancel()?;
            }
            n += 1;
            let emitted = matches!(rec.first(), Some(Value::Bool(true)));
            let row = &rec[1..];
            let p = partition_of(&row[..self.visible], seed, SPILL_PARTITIONS);
            write_distinct_record(&mut parts[p], emitted, row)?;
        }

        let mut non_empty = 0usize;
        let mut sub = Vec::new();
        for mut sf in parts {
            sf.finish_write()?;
            if !sf.is_empty() {
                non_empty += 1;
                sub.push((sf, depth + 1));
            }
        }
        // If every row hashed into a single bucket (all identical keys or collision), jump
        // directly to max depth on the next pop so we don't spin through intermediate depths.
        if non_empty == 1 {
            sub[0].1 = MAX_PARTITION_DEPTH;
        }
        sub.reverse();
        self.pending.extend(sub);
        self.current = None;
        Ok(())
    }

    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        let mut builder = MeteredBatchBuilder::new(&self.types, self.rc);
        if let Some(row) = self.pending_out.take() {
            if builder.try_reserve(row_bytes(&row))? {
                builder.push_row(&row)?;
            } else {
                self.pending_out = Some(row);
                return Ok(builder.finish());
            }
        }
        loop {
            self.rc.check_cancel()?;
            if builder.is_full() {
                break;
            }
            if self.current.is_none() && !self.open_next_partition()? {
                break;
            }
            match self.current.take().expect("opened above") {
                DistinctPart::Hash {
                    mut reader,
                    mut seen,
                    mut held,
                    depth,
                } => {
                    let mut overflow: Option<(bool, Vec<Value>)> = None;
                    let mut eof = false;
                    let mut batch_full = false;
                    let mut scanned = 0usize;
                    while !builder.is_full() {
                        if (scanned & 0x3f) == 0 {
                            self.rc.check_cancel()?;
                        }
                        scanned += 1;
                        let Some(rec) = reader.next_row()? else {
                            eof = true;
                            break;
                        };
                        let emitted = matches!(rec.first(), Some(Value::Bool(true)));
                        let row: Vec<Value> = rec.into_iter().skip(1).collect();
                        let key: Vec<SqlSetKey> =
                            row[..self.visible].iter().cloned().map(SqlSetKey).collect();
                        if seen.contains(&key) {
                            continue;
                        }
                        let bytes = row_bytes(&row[..self.visible]);
                        if !held.try_grow(bytes)? {
                            if seen.is_empty() {
                                // Single key exceeds entire query budget.
                                held.grow(bytes)?;
                            }
                            overflow = Some((emitted, row));
                            break;
                        }
                        seen.insert(key);
                        if !emitted {
                            if builder.try_reserve(row_bytes(&row))? {
                                builder.push_row(&row)?;
                            } else {
                                self.pending_out = Some(row);
                                batch_full = true;
                                break;
                            }
                        }
                    }
                    if let Some((trig_emitted, trig_row)) = overflow {
                        let out = builder.finish();
                        self.repartition_current(
                            seen,
                            reader,
                            held,
                            trig_emitted,
                            trig_row,
                            depth,
                        )?;
                        if out.is_some() {
                            return Ok(out);
                        }
                        builder = MeteredBatchBuilder::new(&self.types, self.rc);
                        continue;
                    }
                    if !eof {
                        self.current = Some(DistinctPart::Hash {
                            reader,
                            seen,
                            held,
                            depth,
                        });
                    }
                    if batch_full || builder.len() > 0 {
                        return Ok(builder.finish());
                    }
                }
                DistinctPart::Sorted {
                    mut rows,
                    mut last_key,
                } => {
                    let mut eof = false;
                    let mut batch_full = false;
                    let mut scanned = 0usize;
                    while !builder.is_full() {
                        if (scanned & 0x3f) == 0 {
                            self.rc.check_cancel()?;
                        }
                        scanned += 1;
                        let Some(rec) = rows.next() else {
                            eof = true;
                            break;
                        };
                        let rec = rec?;
                        let emitted = matches!(rec.first(), Some(Value::Bool(true)));
                        let row: Vec<Value> = rec.into_iter().skip(1).collect();
                        let key: Vec<SqlSetKey> =
                            row[..self.visible].iter().cloned().map(SqlSetKey).collect();
                        if last_key.as_ref() == Some(&key) {
                            continue;
                        }
                        last_key = Some(key);
                        if !emitted {
                            if builder.try_reserve(row_bytes(&row))? {
                                builder.push_row(&row)?;
                            } else {
                                self.pending_out = Some(row);
                                batch_full = true;
                                break;
                            }
                        }
                    }
                    if !eof {
                        self.current = Some(DistinctPart::Sorted { rows, last_key });
                    }
                    if batch_full || builder.len() > 0 {
                        return Ok(builder.finish());
                    }
                }
            }
        }
        Ok(builder.finish())
    }
}

impl Iterator for SpilledDistinctIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch().transpose()
    }
}
