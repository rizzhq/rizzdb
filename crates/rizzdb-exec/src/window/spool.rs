//! Partition-streaming and single-partition spilling window stage (`WindowSpecStream`).
//!
//! Each stage sorts its upstream stream externally via [`RunSorter`] on
//! `(partition_by..., order_by...)`, accumulates one contiguous partition at a time into a
//! [`PartitionSpool`] (spilling to a VFS [`SpillFile`] if a single partition exceeds the memory
//! budget), evaluates all window calls sharing that specification, and streams output batches
//! while holding its [`Reservation`] for the full iterator lifetime.

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::{DataType, Result, ResultBatch, Value};
use rizzdb_txn::{SpillFile, SpillReader};

use crate::expr::{self, Env};
use crate::post_proj::{empty_columns, push_extended_row};
use crate::select::OUT_BATCH_ROWS;
use crate::spill::{OUT_BATCH_BYTES, RunSorter, SortedRowIter, row_bytes};
use crate::storage::Storage;

use super::WindowCall;
use super::eval::eval_partition_in_mem;
use super::frame::keys_equal;
use super::spilled::eval_partition_spilled;

fn call_is_volatile(c: &WindowCall) -> bool {
    c.args.iter().any(rizzdb_sql::TypedExpr::is_volatile)
        || c.filter
            .as_ref()
            .is_some_and(rizzdb_sql::TypedExpr::is_volatile)
        || c.over
            .frame
            .as_ref()
            .is_some_and(|f| f.start.is_volatile() || f.end.is_volatile())
}

/// Accumulates one contiguous partition from [`SortedRowIter`], spilling to a [`SpillFile`] when
/// `Reservation::try_grow` refuses.
enum PartitionSpool<'a> {
    InMem {
        rows: Vec<Vec<Value>>,
        o_keys: Vec<Vec<Value>>,
        held: Reservation<'a>,
    },
    Spilled {
        file: SpillFile,
    },
}

impl<'a> PartitionSpool<'a> {
    fn new(rc: &'a dyn rizzdb_core::ctx::Resources) -> Self {
        Self::InMem {
            rows: Vec::new(),
            o_keys: Vec::new(),
            held: Reservation::new(rc),
        }
    }

    fn push(
        &mut self,
        base_row: Vec<Value>,
        o_key: Vec<Value>,
        storage: &'a dyn Storage,
    ) -> Result<()> {
        match self {
            Self::Spilled { file } => {
                let mut combined = base_row;
                combined.extend(o_key);
                file.append_row(&combined)
            }
            Self::InMem { rows, o_keys, held } => {
                let bytes = row_bytes(&base_row).saturating_add(row_bytes(&o_key));
                const SPOOL_HEADROOM: usize = 32 * 1024;
                let has_headroom = held.resources().remaining_bytes().is_none_or(|rem| {
                    rem >= held
                        .bytes()
                        .saturating_add(bytes)
                        .saturating_add(SPOOL_HEADROOM)
                });
                if has_headroom && held.try_grow(bytes)? {
                    rows.push(base_row);
                    o_keys.push(o_key);
                    return Ok(());
                }
                if let Some(mut sf) = storage.create_spill_file() {
                    let prev_rows = std::mem::take(rows);
                    let prev_keys = std::mem::take(o_keys);
                    for (mut r, k) in prev_rows.into_iter().zip(prev_keys) {
                        r.extend(k);
                        sf.append_row(&r)?;
                    }
                    held.shrink(held.bytes());
                    let mut combined = base_row;
                    combined.extend(o_key);
                    sf.append_row(&combined)?;
                    *self = Self::Spilled { file: sf };
                    return Ok(());
                }
                // Unspillable storage: charge strictly so `MemoryBudgetExceeded` propagates.
                held.grow(bytes)?;
                rows.push(base_row);
                o_keys.push(o_key);
                Ok(())
            }
        }
    }
}

/// Active output stream for one evaluated partition, holding either its in-memory [`Reservation`]
/// or its temporary [`SpillFile`] handles until the partition finishes or is dropped.
enum PartitionOut<'a> {
    InMem {
        rows: Vec<Vec<Value>>,
        win_cols: Vec<Vec<Value>>,
        pos: usize,
        _held: Reservation<'a>,
    },
    Spilled {
        _base_file: SpillFile,
        base_reader: SpillReader,
        _col_files: Vec<SpillFile>,
        col_readers: Vec<SpillReader>,
        base_width: usize,
    },
}

impl PartitionOut<'_> {
    fn next_batch(
        &mut self,
        out_types: &[DataType],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Option<ResultBatch>> {
        match self {
            Self::InMem {
                rows,
                win_cols,
                pos,
                ..
            } => {
                if *pos >= rows.len() {
                    return Ok(None);
                }
                rc.check_cancel()?;
                let end = (*pos + OUT_BATCH_ROWS).min(rows.len());
                let mut cols = empty_columns(out_types, end - *pos);
                let mut computed = Vec::with_capacity(win_cols.len());
                for i in *pos..end {
                    computed.clear();
                    for wc in win_cols.iter() {
                        computed.push(wc[i].clone());
                    }
                    push_extended_row(&mut cols, &rows[i], &computed)?;
                }
                *pos = end;
                Ok(Some(ResultBatch::new(cols)))
            }
            Self::Spilled {
                base_reader,
                col_readers,
                base_width,
                ..
            } => {
                let mut cols = empty_columns(out_types, OUT_BATCH_ROWS.min(256));
                let mut rows_in_batch = 0usize;
                let mut bytes_in_batch = 0usize;
                let mut computed = Vec::with_capacity(col_readers.len());
                while rows_in_batch < OUT_BATCH_ROWS && bytes_in_batch < OUT_BATCH_BYTES {
                    rc.check_cancel()?;
                    let Some(rec) = base_reader.next_row()? else {
                        break;
                    };
                    let base = &rec[..*base_width];
                    computed.clear();
                    for cr in col_readers.iter_mut() {
                        let v = cr
                            .next_row()?
                            .and_then(|mut r| r.pop())
                            .unwrap_or(Value::Null);
                        computed.push(v);
                    }
                    bytes_in_batch = bytes_in_batch
                        .saturating_add(row_bytes(base))
                        .saturating_add(row_bytes(&computed));
                    push_extended_row(&mut cols, base, &computed)?;
                    rows_in_batch += 1;
                }
                if rows_in_batch == 0 {
                    Ok(None)
                } else {
                    Ok(Some(ResultBatch::new(cols)))
                }
            }
        }
    }
}

/// Streaming operator for one window specification group `(partition_by, order_by)`.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct WindowSpecStream<'a> {
    sorted: SortedRowIter<'a>,
    peeked: Option<Vec<Value>>,
    calls: Vec<WindowCall>,
    base_width: usize,
    p_len: usize,
    out_types: Vec<DataType>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    current: Option<PartitionOut<'a>>,
    done: bool,
}

impl<'a> WindowSpecStream<'a> {
    /// Consumes `input` into an external [`RunSorter`] keyed by `(partition_by..., order_by...)`
    /// and returns a streaming partition-by-partition iterator.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        input: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        base_width: usize,
        calls: Vec<WindowCall>,
        out_types: Vec<DataType>,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let first_over = &calls[0].over;
        let p_len = first_over.partition_by.len();
        let o_len = first_over.order_by.len();

        let mut sort_spec = Vec::with_capacity(p_len + o_len);
        for p in 0..p_len {
            sort_spec.push((base_width + p, Order::Asc));
        }
        for (o, ord) in first_over.order_by.iter().enumerate() {
            sort_spec.push((base_width + p_len + o, ord.order));
        }

        let mut sorter = RunSorter::new(sort_spec, env.rc, storage);
        for batch in input {
            env.rc.check_cancel()?;
            let batch = batch?;
            let n = batch.len();
            let batch_bytes = rizzdb_core::query_memory::columns_bytes(batch.columns(), n);
            for i in 0..n {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                let mut row = Vec::with_capacity((base_width + p_len + o_len).min(4096));
                for c in batch.columns() {
                    row.push(c.get(i));
                }
                for pe in &first_over.partition_by {
                    row.push(expr::eval_row(pe, &row[..base_width], &[], &env)?);
                }
                for oe in &first_over.order_by {
                    row.push(expr::eval_row(&oe.expr, &row[..base_width], &[], &env)?);
                }
                sorter.push(row)?;
            }
            sorter.ensure_headroom(
                batch_bytes
                    .max(env.rc.scan_batch_headroom())
                    .saturating_add(8192),
            )?;
        }

        let mut sorted = sorter.finish()?;
        let peeked = sorted.next().transpose()?;
        Ok(Self {
            sorted,
            peeked,
            calls,
            base_width,
            p_len,
            out_types,
            env,
            storage,
            current: None,
            done: false,
        })
    }

    fn load_next_partition(&mut self) -> Result<bool> {
        let Some(first) = self.peeked.take() else {
            self.done = true;
            return Ok(false);
        };
        let p_start = self.base_width;
        let o_start = self.base_width + self.p_len;
        let part_key: Vec<Value> = first[p_start..o_start].to_vec();

        let has_volatile_call = self.calls.iter().any(call_is_volatile);
        let route_spilled_upfront = self.env.rc.metered()
            && has_volatile_call
            && self.calls.iter().all(super::spilled::supports_spilled_eval);
        let mut spool =
            if route_spilled_upfront && let Some(file) = self.storage.create_spill_file() {
                PartitionSpool::Spilled { file }
            } else {
                PartitionSpool::new(self.env.rc)
            };
        let push_sorted_row = |spool: &mut PartitionSpool<'a>, mut row: Vec<Value>| -> Result<()> {
            let o_key = row.split_off(o_start);
            row.truncate(p_start);
            spool.push(row, o_key, self.storage)
        };
        push_sorted_row(&mut spool, first)?;

        while let Some(next_row) = self.sorted.next().transpose()? {
            self.env.rc.check_cancel()?;
            if self.p_len > 0 && !keys_equal(&part_key, &next_row[p_start..o_start]) {
                self.peeked = Some(next_row);
                break;
            }
            push_sorted_row(&mut spool, next_row)?;
        }

        let out = match spool {
            PartitionSpool::InMem {
                rows,
                o_keys,
                mut held,
            } => {
                let mut win_cols = Vec::with_capacity(self.calls.len());
                let mut hit_budget: Option<rizzdb_core::Error> = None;
                let mut executed_volatile = false;
                for call in &self.calls {
                    if call_is_volatile(call) {
                        executed_volatile = true;
                    }
                    match eval_partition_in_mem(call, &rows, &o_keys, &self.env, &mut held) {
                        Ok(col) => win_cols.push(col),
                        Err(e @ rizzdb_core::Error::MemoryBudgetExceeded { .. }) => {
                            hit_budget = Some(e);
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
                if let Some(budget_err) = hit_budget {
                    drop(win_cols);
                    drop(held);
                    if executed_volatile {
                        return Err(budget_err);
                    }
                    let Some(mut sf) = self.storage.create_spill_file() else {
                        return Err(budget_err);
                    };
                    for (mut r, k) in rows.into_iter().zip(o_keys) {
                        self.env.rc.check_cancel()?;
                        r.extend(k);
                        sf.append_row(&r)?;
                    }
                    sf.finish_write()?;
                    let mut col_files = Vec::with_capacity(self.calls.len());
                    for call in &self.calls {
                        col_files.push(eval_partition_spilled(
                            call,
                            &sf,
                            self.base_width,
                            &self.env,
                            self.storage,
                        )?);
                    }
                    let base_reader = sf.reader()?;
                    let mut col_readers = Vec::with_capacity(col_files.len());
                    for cf in &col_files {
                        col_readers.push(cf.reader()?);
                    }
                    PartitionOut::Spilled {
                        _base_file: sf,
                        base_reader,
                        _col_files: col_files,
                        col_readers,
                        base_width: self.base_width,
                    }
                } else {
                    PartitionOut::InMem {
                        rows,
                        win_cols,
                        pos: 0,
                        _held: held,
                    }
                }
            }
            PartitionSpool::Spilled { mut file } => {
                file.finish_write()?;
                let mut col_files = Vec::with_capacity(self.calls.len());
                for call in &self.calls {
                    col_files.push(eval_partition_spilled(
                        call,
                        &file,
                        self.base_width,
                        &self.env,
                        self.storage,
                    )?);
                }
                let base_reader = file.reader()?;
                let mut col_readers = Vec::with_capacity(col_files.len());
                for cf in &col_files {
                    col_readers.push(cf.reader()?);
                }
                PartitionOut::Spilled {
                    _base_file: file,
                    base_reader,
                    _col_files: col_files,
                    col_readers,
                    base_width: self.base_width,
                }
            }
        };
        self.current = Some(out);
        Ok(true)
    }
}

impl Iterator for WindowSpecStream<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            if let Some(out) = self.current.as_mut() {
                match out.next_batch(&self.out_types, self.env.rc) {
                    Ok(Some(batch)) => return Some(Ok(batch)),
                    Ok(None) => {
                        self.current = None;
                    }
                    Err(e) => {
                        self.done = true;
                        self.current = None;
                        return Some(Err(e));
                    }
                }
            }
            match self.load_next_partition() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}
