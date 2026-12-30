//! Streaming and spillable SQL set operations (`UNION [ALL]`, `INTERSECT [ALL]`,
//! `EXCEPT [ALL]`) with exact SQL multiset semantics (`SqlSetKey` equality: `NULL == NULL`,
//! `-0.0 == 0.0`, `NaN == NaN`, mixed-scale `Decimal` equal) and strict RAII [`Reservation`]
//! ownership.
//!
//! - `UNION ALL` chains streams with zero buffering.
//! - `UNION` (distinct) deduplicates in memory under a [`Reservation`] and hands off seamlessly
//!   to [`SpilledDistinctIter`] when `try_grow` refuses.
//! - `INTERSECT [ALL]` and `EXCEPT [ALL]` sort both inputs externally via [`RunSorter`] and run
//!   an $O(1)$-RAM sorted merge (PostgreSQL `nodeSetOp.c` `SETOP_SORTED` model).

use rizzdb_core::FoldSet;
use std::cmp::Ordering;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Column, DataType, Result, ResultBatch, SqlSetKey, Value};
use rizzdb_sql::SetOp;

use crate::expr::Env;
use crate::spill::{
    MeteredBatchBuilder, OUT_BATCH_BYTES, RunSorter, SortedRowIter, SpilledDistinctIter, cmp_rows,
    row_bytes,
};
use crate::storage::Storage;
use crate::subquery::Statement;

fn set_key_row_bytes(key: &[SqlSetKey]) -> usize {
    key.iter()
        .map(|k| value_bytes(&k.0))
        .sum::<usize>()
        .saturating_add(64)
}

fn rows_sql_eq(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| SqlSetKey(x.clone()) == SqlSetKey(y.clone()))
}

/// Defers opening a downstream set-operation arm until the preceding arm has been fully drained
/// and dropped, preventing concurrent reservation stacking across blocking arms (`ADR-0080`).
struct LazyArmIter<'a> {
    pending: Option<(&'a Statement, Env<'a>, &'a dyn Storage)>,
    active: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
}

impl<'a> LazyArmIter<'a> {
    fn new(arm: &'a Statement, env: Env<'a>, storage: &'a dyn Storage) -> Self {
        Self {
            pending: Some((arm, env, storage)),
            active: None,
        }
    }
}

impl Iterator for LazyArmIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.active.is_none() {
            let (arm, env, storage) = self.pending.take()?;
            match arm.run(env, storage) {
                Ok(it) => self.active = Some(it),
                Err(e) => return Some(Err(e)),
            }
        }
        let next = self.active.as_mut().expect("opened above").next();
        if next.is_none() {
            self.active = None;
        }
        next
    }
}

/// Evaluates a left-to-right chain of `UNION | INTERSECT | EXCEPT [ALL]` arms with spilling
/// support, lazy arm opening, and strict RAII [`Reservation`] ownership.
pub(crate) fn open_set_op_rows<'a>(
    arms: &'a [Statement],
    ops: &'a [(SetOp, bool)],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
    let mut acc: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> =
        arms[0].run(env.clone(), storage)?;
    for (&(op, all), arm) in ops.iter().zip(&arms[1..]) {
        match op {
            SetOp::Union if all => {
                let right = LazyArmIter::new(arm, env.clone(), storage);
                acc = Box::new(acc.chain(right));
            }
            SetOp::Union => {
                let right = LazyArmIter::new(arm, env.clone(), storage);
                acc = Box::new(UnionDistinctIter::new(
                    Box::new(acc.chain(right)),
                    env.rc,
                    storage,
                ));
            }
            SetOp::Intersect | SetOp::Except => {
                acc = Box::new(SortedSetOpIter::open(
                    acc,
                    arm,
                    env.clone(),
                    op,
                    all,
                    storage,
                )?);
            }
        }
    }
    Ok(acc)
}

/// Streaming `UNION` distinct iterator that starts in-memory under a [`Reservation`] and spills
/// to [`SpilledDistinctIter`] when `try_grow` refuses.
struct UnionDistinctIter<'a> {
    state: UnionDistinctState<'a>,
    rc: &'a dyn Resources,
    storage: &'a dyn Storage,
}

enum UnionDistinctState<'a> {
    InMem {
        input: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        seen: FoldSet<Vec<SqlSetKey>>,
        held: Reservation<'a>,
        max_batch_bytes: usize,
    },
    Spilled(Box<SpilledDistinctIter<'a>>),
    Done,
}

impl<'a> UnionDistinctIter<'a> {
    fn new(
        input: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        rc: &'a dyn Resources,
        storage: &'a dyn Storage,
    ) -> Self {
        let seed = rc.hash_seed();
        Self {
            state: UnionDistinctState::InMem {
                input,
                seen: FoldSet::with_seed(seed),
                held: Reservation::new(rc),
                max_batch_bytes: 0,
            },
            rc,
            storage,
        }
    }
}

impl Iterator for UnionDistinctIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Err(e) = self.rc.check_cancel() {
                self.state = UnionDistinctState::Done;
                return Some(Err(e));
            }
            match &mut self.state {
                UnionDistinctState::Done => return None,
                UnionDistinctState::Spilled(it) => {
                    let next = it.next();
                    if next.is_none() {
                        self.state = UnionDistinctState::Done;
                    }
                    return next;
                }
                UnionDistinctState::InMem {
                    input,
                    seen,
                    held,
                    max_batch_bytes,
                } => {
                    let batch = match input.next()? {
                        Ok(b) => b,
                        Err(e) => {
                            self.state = UnionDistinctState::Done;
                            return Some(Err(e));
                        }
                    };
                    if batch.is_empty() {
                        continue;
                    }
                    *max_batch_bytes = (*max_batch_bytes).max(
                        rizzdb_core::query_memory::columns_bytes(batch.columns(), batch.len()),
                    );
                    let mut keep = Vec::new();
                    let mut spill_from: Option<usize> = None;
                    for r in 0..batch.len() {
                        let key: Vec<SqlSetKey> = batch
                            .columns()
                            .iter()
                            .map(|c| SqlSetKey(c.get(r)))
                            .collect();
                        if seen.contains(&key) {
                            continue;
                        }
                        let bytes = set_key_row_bytes(&key);
                        match held.try_grow(bytes) {
                            Ok(true) => {
                                seen.insert(key);
                                keep.push(r);
                            }
                            Ok(false) => {
                                if self.storage.create_spill_file().is_some() {
                                    spill_from = Some(r);
                                    break;
                                }
                                if let Err(e) = held.grow(bytes) {
                                    self.state = UnionDistinctState::Done;
                                    return Some(Err(e));
                                }
                                seen.insert(key);
                                keep.push(r);
                            }
                            Err(e) => {
                                self.state = UnionDistinctState::Done;
                                return Some(Err(e));
                            }
                        }
                    }

                    let proactive_spill = spill_from.is_none()
                        && !seen.is_empty()
                        && self.storage.create_spill_file().is_some()
                        && self.rc.remaining_bytes().is_some_and(|rem| {
                            rem < (*max_batch_bytes)
                                .max(OUT_BATCH_BYTES)
                                .max(self.rc.scan_batch_headroom())
                                .saturating_add(8192)
                        });

                    if spill_from.is_some() || proactive_spill {
                        let types: Vec<DataType> =
                            batch.columns().iter().map(Column::data_type).collect();
                        let width = types.len();
                        let emitted_batch = if keep.is_empty() {
                            None
                        } else {
                            let cols: Vec<Column> =
                                batch.columns().iter().map(|c| c.gather(&keep)).collect();
                            Some(ResultBatch::new(cols))
                        };
                        let UnionDistinctState::InMem {
                            mut input,
                            seen,
                            held,
                            ..
                        } = std::mem::replace(&mut self.state, UnionDistinctState::Done)
                        else {
                            unreachable!();
                        };
                        drop(held);
                        let buffered = spill_from.map(|start_r| (&batch, start_r));
                        match SpilledDistinctIter::new(
                            width,
                            types,
                            seen,
                            buffered,
                            &mut *input,
                            self.rc,
                            self.storage,
                        ) {
                            Ok(spilled) => {
                                self.state = UnionDistinctState::Spilled(Box::new(spilled));
                                if let Some(b) = emitted_batch {
                                    return Some(Ok(b));
                                }
                                continue;
                            }
                            Err(e) => return Some(Err(e)),
                        }
                    }

                    if !keep.is_empty() {
                        let cols: Vec<Column> =
                            batch.columns().iter().map(|c| c.gather(&keep)).collect();
                        return Some(Ok(ResultBatch::new(cols)));
                    }
                }
            }
        }
    }
}

/// $O(1)$-RAM sorted merge iterator for `INTERSECT [ALL]` and `EXCEPT [ALL]`, backed by two
/// external [`RunSorter`] streams.
struct SortedSetOpIter<'a> {
    left: SortedRowIter<'a>,
    right: SortedRowIter<'a>,
    left_peek: Option<Vec<Value>>,
    right_peek: Option<Vec<Value>>,
    sort_spec: Vec<(usize, Order)>,
    types: Vec<DataType>,
    op: SetOp,
    all: bool,
    pending_row: Option<(Vec<Value>, usize)>,
    rc: &'a dyn Resources,
    done: bool,
}

impl<'a> SortedSetOpIter<'a> {
    fn open(
        left_in: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        right_arm: &'a Statement,
        env: Env<'a>,
        op: SetOp,
        all: bool,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let rc = env.rc;
        let mut types: Vec<DataType> = Vec::new();
        let mut left_sorter: Option<RunSorter<'a>> = None;
        for batch in left_in {
            rc.check_cancel()?;
            let batch = batch?;
            if types.is_empty() && !batch.columns().is_empty() {
                types = batch.columns().iter().map(Column::data_type).collect();
            }
            if batch.is_empty() {
                continue;
            }
            let sorter = left_sorter.get_or_insert_with(|| {
                let spec = (0..types.len()).map(|i| (i, Order::Asc)).collect();
                RunSorter::new(spec, rc, storage)
            });
            let batch_bytes =
                rizzdb_core::query_memory::columns_bytes(batch.columns(), batch.len());
            for r in 0..batch.len() {
                sorter.push(batch.columns().iter().map(|c| c.get(r)).collect())?;
            }
            sorter.ensure_headroom(crate::spill::sort_upstream_headroom(batch_bytes, rc))?;
        }

        let Some(mut left_sorter) = left_sorter else {
            // Empty left input: both INTERSECT and EXCEPT produce empty output.
            let empty_left = RunSorter::new(Vec::new(), rc, storage).finish()?;
            let empty_right = RunSorter::new(Vec::new(), rc, storage).finish()?;
            return Ok(Self {
                left: empty_left,
                right: empty_right,
                left_peek: None,
                right_peek: None,
                sort_spec: Vec::new(),
                types,
                op,
                all,
                pending_row: None,
                rc,
                done: true,
            });
        };

        // Spill left to disk before opening the right arm when memory is tight so zero left-arm
        // buffers or merge heaps remain live while the right arm executes (`ADR-0080`).
        let spill_left = storage.create_spill_file().is_some()
            && rc
                .remaining_bytes()
                .is_some_and(|rem| rem < rc.scan_batch_headroom().max(64 * 1024).saturating_mul(8));
        if spill_left {
            left_sorter.spill_to_disk()?;
        }

        // Open the right arm lazily only after `left_in` has been dropped and `left_sorter` has
        // flushed its runs, so blocking arms never stack reservations concurrently (`ADR-0080`).
        let right_in = right_arm.run(env, storage)?;
        let sort_spec: Vec<(usize, Order)> = (0..types.len()).map(|i| (i, Order::Asc)).collect();
        let mut right_sorter = RunSorter::new(sort_spec.clone(), rc, storage);
        for batch in right_in {
            rc.check_cancel()?;
            let batch = batch?;
            let batch_bytes =
                rizzdb_core::query_memory::columns_bytes(batch.columns(), batch.len());
            for r in 0..batch.len() {
                right_sorter.push(batch.columns().iter().map(|c| c.get(r)).collect())?;
            }
            right_sorter.ensure_headroom(crate::spill::sort_upstream_headroom(batch_bytes, rc))?;
        }

        let mut left = left_sorter.finish()?;
        let mut right = right_sorter.finish()?;
        let left_peek = left.next().transpose()?;
        let right_peek = right.next().transpose()?;
        Ok(Self {
            left,
            right,
            left_peek,
            right_peek,
            sort_spec,
            types,
            op,
            all,
            pending_row: None,
            rc,
            done: false,
        })
    }

    /// Advances to the next distinct left key group and returns `(row, emit_count)`.
    fn next_emit_group(&mut self) -> Result<Option<(Vec<Value>, usize)>> {
        while let Some(key) = self.left_peek.take() {
            self.rc.check_cancel()?;
            let mut lc = 1usize;
            while let Some(next) = self.left.next().transpose()? {
                if (lc & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                if rows_sql_eq(&key, &next) {
                    lc += 1;
                } else {
                    self.left_peek = Some(next);
                    break;
                }
            }

            // Advance right past any keys strictly less than `key`.
            let mut skipped = 0usize;
            while let Some(ref rk) = self.right_peek {
                if (skipped & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                skipped += 1;
                if cmp_rows(rk, &key, &self.sort_spec) == Ordering::Less {
                    self.right_peek = self.right.next().transpose()?;
                } else {
                    break;
                }
            }

            // Count matching right rows equal to `key`.
            let mut rc = 0usize;
            while let Some(ref rk) = self.right_peek {
                if (rc & 0x3f) == 0 {
                    self.rc.check_cancel()?;
                }
                if rows_sql_eq(rk, &key) {
                    rc += 1;
                    self.right_peek = self.right.next().transpose()?;
                } else {
                    break;
                }
            }

            let emit = match (self.op, self.all) {
                (SetOp::Intersect, false) => usize::from(rc > 0),
                (SetOp::Intersect, true) => lc.min(rc),
                (SetOp::Except, false) => usize::from(rc == 0),
                (SetOp::Except, true) => lc.saturating_sub(rc),
                (SetOp::Union, _) => unreachable!(),
            };
            if emit > 0 {
                return Ok(Some((key, emit)));
            }
        }
        Ok(None)
    }
}

impl Iterator for SortedSetOpIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut builder = MeteredBatchBuilder::new(&self.types, self.rc);
        while !builder.is_full() {
            if let Err(e) = self.rc.check_cancel() {
                self.done = true;
                return Some(Err(e));
            }
            if let Some((row, mut rem)) = self.pending_row.take() {
                match builder.try_reserve(row_bytes(&row)) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.pending_row = Some((row, rem));
                        break;
                    }
                    Err(e) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                }
                if let Err(e) = builder.push_row(&row) {
                    self.done = true;
                    return Some(Err(e));
                }
                rem -= 1;
                if rem > 0 {
                    self.pending_row = Some((row, rem));
                }
                continue;
            }
            match self.next_emit_group() {
                Ok(Some((row, count))) => {
                    self.pending_row = Some((row, count));
                }
                Ok(None) => {
                    self.done = true;
                    break;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        builder.finish().map(Ok)
    }
}
