//! Shared spillable CTE spools (`CteSpool`, `CteSpoolBuilder`), RAII `Reservation`-owning
//! batch iterators (`SpillableBatchIter`), and materialized / recursive CTE evaluation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{Column, DataType, Result, ResultBatch, SqlSetKey, Value};
use rizzdb_txn::{OwnedSpillReader, SpillFile, SpillReader};

use crate::expr::Env;
use crate::select::OUT_BATCH_ROWS;
use crate::spill::{OUT_BATCH_BYTES, RunSorter, row_bytes, rows_to_batch};
use crate::storage::Storage;

use super::{PlannedCte, Statement};

const CTE_COALESCE_ROWS: usize = 1024;

fn cte_batch_overhead(cols: &[Column]) -> usize {
    std::mem::size_of::<ResultBatch>()
        + cols
            .len()
            .saturating_mul(std::mem::size_of::<Column>() + 64)
}

/// A materialized CTE table shared across one or more `CteScan` references.
///
/// Fits in memory up to the statement's memory budget; spills transparently to a VFS
/// [`SpillFile`] when memory is tight so multiple readers can scan it independently in $O(1)$ RAM.
#[derive(Debug)]
pub struct CteSpool {
    inner: CteSpoolKind,
}

#[derive(Debug)]
enum CteSpoolKind {
    InMem {
        batches: Vec<ResultBatch>,
    },
    Spilled {
        file: SpillFile,
        types: Vec<DataType>,
    },
}

impl CteSpool {
    /// Returns `true` if this spool holds zero rows.
    pub(crate) fn is_empty(&self) -> bool {
        match &self.inner {
            CteSpoolKind::InMem { batches } => batches.iter().all(ResultBatch::is_empty),
            CteSpoolKind::Spilled { file, .. } => file.is_empty(),
        }
    }

    /// Opens an independent streaming scan over this spool.
    pub(crate) fn scan<'a>(
        self: Arc<Self>,
        rc: &'a dyn Resources,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        match &self.inner {
            CteSpoolKind::InMem { .. } => Ok(Box::new(InMemCteScan {
                spool: self,
                idx: 0,
            })),
            CteSpoolKind::Spilled { file, types } => {
                let reader = file.reader()?;
                let types = types.clone();
                Ok(Box::new(SpilledCteScan {
                    _spool: self,
                    reader,
                    types,
                    rc,
                    done: false,
                }))
            }
        }
    }
}

struct InMemCteScan {
    spool: Arc<CteSpool>,
    idx: usize,
}

impl Iterator for InMemCteScan {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let CteSpoolKind::InMem { batches } = &self.spool.inner else {
            return None;
        };
        let b = batches.get(self.idx)?.clone();
        self.idx += 1;
        Some(Ok(b))
    }
}

// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct SpilledCteScan<'a> {
    _spool: Arc<CteSpool>,
    reader: SpillReader,
    types: Vec<DataType>,
    rc: &'a dyn Resources,
    done: bool,
}

impl Iterator for SpilledCteScan<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match read_spill_batch(&mut self.reader, &self.types, self.rc) {
            Ok(Some(b)) => Some(Ok(b)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

fn read_spill_batch(
    reader: &mut SpillReader,
    types: &[DataType],
    rc: &dyn Resources,
) -> Result<Option<ResultBatch>> {
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    while rows.len() < OUT_BATCH_ROWS && bytes < OUT_BATCH_BYTES {
        rc.check_cancel()?;
        let Some(row) = reader.next_row()? else {
            break;
        };
        bytes = bytes.saturating_add(row_bytes(&row));
        rows.push(row);
    }
    if rows.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rows_to_batch(&rows, types)))
    }
}

/// Strict RAII batch iterator that keeps its [`Reservation`] (or [`OwnedSpillReader`]) alive
/// until every batch is consumed or the iterator is dropped.
pub(crate) enum SpillableBatchIter<'a> {
    InMem {
        iter: std::vec::IntoIter<ResultBatch>,
        _held: Reservation<'a>,
    },
    Spilled {
        reader: OwnedSpillReader,
        types: Vec<DataType>,
        rc: &'a dyn Resources,
        done: bool,
    },
}

impl Iterator for SpillableBatchIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::InMem { iter, .. } => iter.next().map(Ok),
            Self::Spilled {
                reader,
                types,
                rc,
                done,
            } => {
                if *done {
                    return None;
                }
                let mut rows = Vec::new();
                let mut bytes = 0usize;
                while rows.len() < OUT_BATCH_ROWS && bytes < OUT_BATCH_BYTES {
                    if let Err(e) = rc.check_cancel() {
                        *done = true;
                        return Some(Err(e));
                    }
                    match reader.next_row() {
                        Ok(Some(row)) => {
                            bytes = bytes.saturating_add(row_bytes(&row));
                            rows.push(row);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            *done = true;
                            return Some(Err(e));
                        }
                    }
                }
                if rows.is_empty() {
                    *done = true;
                    None
                } else {
                    Some(Ok(rows_to_batch(&rows, types)))
                }
            }
        }
    }
}

/// Coalesces small batches into a [`CteSpool`] or [`SpillableBatchIter`], automatically spilling
/// to a VFS [`SpillFile`] when `Reservation::try_grow` refuses.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct CteSpoolBuilder<'a> {
    state: BuilderState,
    held: Reservation<'a>,
    rc: &'a dyn Resources,
    types: Vec<DataType>,
    storage: &'a dyn Storage,
}

enum BuilderState {
    InMem {
        batches: Vec<ResultBatch>,
        pending: Option<Vec<Column>>,
        pending_len: usize,
    },
    Spilled {
        file: SpillFile,
    },
}

impl<'a> CteSpoolBuilder<'a> {
    pub(crate) fn new(rc: &'a dyn Resources, storage: &'a dyn Storage) -> Self {
        Self {
            state: BuilderState::InMem {
                batches: Vec::new(),
                pending: None,
                pending_len: 0,
            },
            held: Reservation::new(rc),
            rc,
            types: Vec::new(),
            storage,
        }
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        match &self.state {
            BuilderState::InMem { .. } => 0,
            BuilderState::Spilled { file } => file.bytes_written(),
        }
    }

    pub(crate) fn push(&mut self, b: &ResultBatch) -> Result<()> {
        if b.is_empty() {
            return Ok(());
        }
        if self.types.is_empty() {
            self.types = b.columns().iter().map(Column::data_type).collect();
        }
        let data_bytes = columns_bytes(b.columns(), b.len());
        match &mut self.state {
            BuilderState::Spilled { file } => write_batch_to_spill(file, b),
            BuilderState::InMem { .. } => {
                let need = data_bytes.saturating_add(cte_batch_overhead(b.columns()));
                if self.held.try_grow(need)? {
                    self.push_in_mem(b);
                    let headroom = data_bytes
                        .max(self.rc.scan_batch_headroom())
                        .saturating_add(8192);
                    if self.rc.remaining_bytes().is_some_and(|rem| rem < headroom)
                        && let Some(mut sf) = self.storage.create_spill_file()
                    {
                        self.flush_in_mem_to_spill(&mut sf)?;
                        self.held.shrink(self.held.bytes());
                        self.state = BuilderState::Spilled { file: sf };
                    }
                    return Ok(());
                }
                if let Some(mut sf) = self.storage.create_spill_file() {
                    self.flush_in_mem_to_spill(&mut sf)?;
                    write_batch_to_spill(&mut sf, b)?;
                    self.held.shrink(self.held.bytes());
                    self.state = BuilderState::Spilled { file: sf };
                    return Ok(());
                }
                self.held.grow(need)?;
                self.push_in_mem(b);
                Ok(())
            }
        }
    }

    fn push_in_mem(&mut self, b: &ResultBatch) {
        let BuilderState::InMem {
            batches,
            pending,
            pending_len,
        } = &mut self.state
        else {
            unreachable!();
        };
        if b.len() >= CTE_COALESCE_ROWS {
            if let Some(cols) = pending.take()
                && *pending_len > 0
            {
                batches.push(ResultBatch::new(cols));
            }
            *pending_len = 0;
            batches.push(b.clone());
            return;
        }
        let schema_matches = pending.as_ref().is_some_and(|cols| {
            cols.len() == b.columns().len()
                && cols
                    .iter()
                    .zip(b.columns())
                    .all(|(a, x)| a.data_type() == x.data_type())
        });
        if !schema_matches
            || (*pending_len > 0 && pending_len.saturating_add(b.len()) > CTE_COALESCE_ROWS)
        {
            if let Some(cols) = pending.take()
                && *pending_len > 0
            {
                batches.push(ResultBatch::new(cols));
            }
            *pending_len = 0;
        }
        if pending.is_none() {
            *pending = Some(
                b.columns()
                    .iter()
                    .map(|c| Column::empty(c.data_type()))
                    .collect(),
            );
        }
        if let Some(cols) = pending.as_mut() {
            for (dst, src) in cols.iter_mut().zip(b.columns()) {
                dst.append(src, 0..b.len());
            }
            *pending_len += b.len();
        }
        if *pending_len >= CTE_COALESCE_ROWS {
            if let Some(cols) = pending.take() {
                batches.push(ResultBatch::new(cols));
            }
            *pending_len = 0;
        }
    }

    fn flush_in_mem_to_spill(&mut self, sf: &mut SpillFile) -> Result<()> {
        let BuilderState::InMem {
            batches,
            pending,
            pending_len,
        } = &mut self.state
        else {
            return Ok(());
        };
        for b in batches.drain(..) {
            write_batch_to_spill(sf, &b)?;
        }
        if let Some(cols) = pending.take()
            && *pending_len > 0
        {
            write_batch_to_spill(sf, &ResultBatch::new(cols))?;
        }
        *pending_len = 0;
        Ok(())
    }

    /// Finishes into a shared [`CteSpool`] plus its active [`Reservation`].
    pub(crate) fn finish_spool(self) -> Result<(Arc<CteSpool>, Reservation<'a>)> {
        let inner = match self.state {
            BuilderState::InMem {
                mut batches,
                pending,
                pending_len,
            } => {
                if let Some(cols) = pending
                    && pending_len > 0
                {
                    batches.push(ResultBatch::new(cols));
                }
                CteSpoolKind::InMem { batches }
            }
            BuilderState::Spilled { mut file } => {
                file.finish_write()?;
                CteSpoolKind::Spilled {
                    file,
                    types: self.types,
                }
            }
        };
        #[allow(clippy::arc_with_non_send_sync)]
        Ok((Arc::new(CteSpool { inner }), self.held))
    }

    /// Finishes into a strict RAII [`SpillableBatchIter`] owning the [`Reservation`] or
    /// [`OwnedSpillReader`].
    pub(crate) fn finish_iter(self, rc: &'a dyn Resources) -> Result<SpillableBatchIter<'a>> {
        match self.state {
            BuilderState::InMem {
                mut batches,
                pending,
                pending_len,
            } => {
                if let Some(cols) = pending
                    && pending_len > 0
                {
                    batches.push(ResultBatch::new(cols));
                }
                Ok(SpillableBatchIter::InMem {
                    iter: batches.into_iter(),
                    _held: self.held,
                })
            }
            BuilderState::Spilled { file } => Ok(SpillableBatchIter::Spilled {
                reader: file.into_reader()?,
                types: self.types,
                rc,
                done: false,
            }),
        }
    }
}

fn write_batch_to_spill(sf: &mut SpillFile, b: &ResultBatch) -> Result<()> {
    let mut row = Vec::with_capacity(b.columns().len());
    for r in 0..b.len() {
        row.clear();
        for c in b.columns() {
            row.push(c.get(r));
        }
        sf.append_row(&row)?;
    }
    Ok(())
}

pub(crate) type CteTables = HashMap<String, Arc<CteSpool>>;

/// Evaluates a list of materialized and/or recursive CTEs in declaration order, returning the
/// map of shared [`CteSpool`]s and their live [`Reservation`]s.
pub(crate) fn eval_ctes<'a>(
    ctes: &[PlannedCte],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<(CteTables, Vec<Reservation<'a>>)> {
    let mut tables: HashMap<String, Arc<CteSpool>> = env.cte_tables.cloned().unwrap_or_default();
    let mut reservations: Vec<Reservation<'a>> = Vec::new();

    for cte in ctes {
        match cte {
            PlannedCte::Materialized { name, query } => {
                let cte_env = Env {
                    cte_tables: Some(&tables),
                    ..env
                };
                let mut builder = CteSpoolBuilder::new(env.rc, storage);
                query.for_each(cte_env, storage, &mut |b| {
                    env.rc.check_cancel()?;
                    builder.push(&b)?;
                    Ok(true)
                })?;
                let (spool, held) = builder.finish_spool()?;
                tables.insert(name.clone(), spool);
                reservations.push(held);
            }
            PlannedCte::Recursive {
                name,
                union_all,
                anchor,
                step,
            } => {
                let (spool, held) =
                    eval_one_recursive(name, *union_all, anchor, step, &mut tables, env, storage)?;
                tables.insert(name.clone(), spool);
                reservations.push(held);
            }
        }
    }
    Ok((tables, reservations))
}

/// Safety cap on recursive CTE fixpoint iterations (prevents unbounded non-terminating loops when
/// `statement_timeout` is unset while permitting multi-million-step finite workloads).
const MAX_RECURSIVE_CTE_ITERATIONS: usize = 10_000_000;
/// Safety cap on spilled bytes accumulated by a single recursive CTE spool.
const MAX_RECURSIVE_SPILL_BYTES: u64 = 512 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
fn eval_one_recursive<'a>(
    name: &str,
    union_all: bool,
    anchor: &Statement,
    step: &Statement,
    tables: &mut HashMap<String, Arc<CteSpool>>,
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<(Arc<CteSpool>, Reservation<'a>)> {
    let mut seen: Option<HashSet<Vec<SqlSetKey>>> = (!union_all).then(HashSet::new);
    let mut seen_held = Reservation::new(env.rc);
    let mut total = CteSpoolBuilder::new(env.rc, storage);
    let mut seen_spill: Option<SpillFile> = None;
    let mut seen_spill_sorted = false;

    let anchor_env = Env {
        cte_tables: Some(tables),
        ..env
    };
    let (mut working, mut working_held) = collect_recursive_step(
        anchor,
        anchor_env,
        env.rc,
        union_all,
        &mut seen,
        &mut seen_held,
        &mut seen_spill,
        &mut seen_spill_sorted,
        storage,
    )?;
    append_spool_to_builder(&working, &mut total, env.rc)?;

    let mut iterations = 0usize;
    while !working.is_empty() {
        env.rc.check_cancel()?;
        iterations += 1;
        if iterations > MAX_RECURSIVE_CTE_ITERATIONS {
            return Err(rizzdb_core::Error::InvalidQuery {
                message: format!(
                    "recursive CTE {name:?} exceeded maximum iteration limit ({MAX_RECURSIVE_CTE_ITERATIONS})"
                ),
            });
        }
        if total.spilled_bytes() > MAX_RECURSIVE_SPILL_BYTES {
            return Err(rizzdb_core::Error::InvalidQuery {
                message: format!(
                    "recursive CTE {name:?} exceeded maximum spill size ({MAX_RECURSIVE_SPILL_BYTES} bytes)"
                ),
            });
        }
        tables.insert(name.to_owned(), Arc::clone(&working));
        let step_env = Env {
            cte_tables: Some(tables),
            ..env
        };
        let (next_working, next_held) = collect_recursive_step(
            step,
            step_env,
            env.rc,
            union_all,
            &mut seen,
            &mut seen_held,
            &mut seen_spill,
            &mut seen_spill_sorted,
            storage,
        )?;
        append_spool_to_builder(&next_working, &mut total, env.rc)?;
        drop(working);
        drop(working_held);
        working = next_working;
        working_held = next_held;
    }
    drop(working);
    drop(working_held);
    drop(seen);
    drop(seen_held);
    drop(seen_spill);

    total.finish_spool()
}

fn append_spool_to_builder(
    spool: &Arc<CteSpool>,
    builder: &mut CteSpoolBuilder<'_>,
    rc: &dyn Resources,
) -> Result<()> {
    for b in Arc::clone(spool).scan(rc)? {
        rc.check_cancel()?;
        builder.push(&b?)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_recursive_step<'a>(
    stmt: &Statement,
    step_env: Env<'_>,
    rc: &'a dyn Resources,
    union_all: bool,
    seen: &mut Option<HashSet<Vec<SqlSetKey>>>,
    seen_held: &mut Reservation<'_>,
    seen_spill: &mut Option<SpillFile>,
    seen_spill_sorted: &mut bool,
    storage: &'a dyn Storage,
) -> Result<(Arc<CteSpool>, Reservation<'a>)> {
    if union_all {
        let mut out = CteSpoolBuilder::new(rc, storage);
        stmt.for_each(step_env, storage, &mut |b| {
            rc.check_cancel()?;
            out.push(&b)?;
            Ok(true)
        })?;
        return out.finish_spool();
    }

    // `UNION` (distinct): try in-memory `HashSet`; if budget refuses, switch to external sorted
    // anti-join against `seen_spill`.
    let mut raw_overflow: Option<(Vec<DataType>, RunSorter<'a>)> = None;
    let mut out = CteSpoolBuilder::new(rc, storage);
    stmt.for_each(step_env, storage, &mut |b| {
        rc.check_cancel()?;
        if b.is_empty() {
            return Ok(true);
        }
        if let Some((_, sorter)) = raw_overflow.as_mut() {
            for r in 0..b.len() {
                let row: Vec<Value> = b.columns().iter().map(|c| c.get(r)).collect();
                sorter.push(row)?;
            }
            return Ok(true);
        }
        if let Some(set) = seen.as_mut() {
            let mut keep = Vec::new();
            let mut spilled_mid_batch = false;
            for r in 0..b.len() {
                let key: Vec<SqlSetKey> = b.columns().iter().map(|c| SqlSetKey(c.get(r))).collect();
                if set.contains(&key) {
                    continue;
                }
                let bytes = key
                    .iter()
                    .map(|k| value_bytes(&k.0))
                    .sum::<usize>()
                    .saturating_add(64);
                if seen_held.try_grow(bytes)? {
                    set.insert(key);
                    keep.push(r);
                } else if let Some(mut sf) = storage.create_spill_file() {
                    // Flush existing `seen` set to `seen_spill`, free `seen`, and route remaining
                    // rows of this step through `RunSorter`.
                    for (drained, k) in set.drain().enumerate() {
                        if drained.is_multiple_of(256) {
                            rc.check_cancel()?;
                        }
                        let vals: Vec<Value> = k.into_iter().map(|x| x.0).collect();
                        sf.append_row(&vals)?;
                    }
                    sf.finish_write()?;
                    seen_held.shrink(seen_held.bytes());
                    *seen_spill = Some(sf);
                    *seen_spill_sorted = false;
                    let types: Vec<DataType> = b.columns().iter().map(Column::data_type).collect();
                    let sort_spec: Vec<(usize, Order)> =
                        (0..types.len()).map(|i| (i, Order::Asc)).collect();
                    let mut sorter = RunSorter::new(sort_spec, rc, storage);
                    for rr in r..b.len() {
                        let row: Vec<Value> = b.columns().iter().map(|c| c.get(rr)).collect();
                        sorter.push(row)?;
                    }
                    raw_overflow = Some((types, sorter));
                    spilled_mid_batch = true;
                    break;
                } else {
                    seen_held.grow(bytes)?;
                    set.insert(key);
                    keep.push(r);
                }
            }
            if !keep.is_empty() {
                let cols: Vec<Column> = b.columns().iter().map(|c| c.gather(&keep)).collect();
                out.push(&ResultBatch::new(cols))?;
            }
            if spilled_mid_batch {
                *seen = None;
            }
            return Ok(true);
        }
        // Already in spilled-seen mode: push all rows into `RunSorter`.
        let types: Vec<DataType> = b.columns().iter().map(Column::data_type).collect();
        let sort_spec: Vec<(usize, Order)> = (0..types.len()).map(|i| (i, Order::Asc)).collect();
        let mut sorter = RunSorter::new(sort_spec, rc, storage);
        for r in 0..b.len() {
            let row: Vec<Value> = b.columns().iter().map(|c| c.get(r)).collect();
            sorter.push(row)?;
        }
        raw_overflow = Some((types, sorter));
        Ok(true)
    })?;

    if let Some((types, cand_sorter)) = raw_overflow {
        let sort_spec: Vec<(usize, Order)> = (0..types.len()).map(|i| (i, Order::Asc)).collect();
        let mut cand_it = cand_sorter.finish()?;
        let mut seen_it: Box<dyn Iterator<Item = Result<Vec<Value>>> + '_> = if *seen_spill_sorted {
            if let Some(sf) = seen_spill.as_ref() {
                let mut reader = sf.reader()?;
                Box::new(std::iter::from_fn(move || reader.next_row().transpose()))
            } else {
                Box::new(std::iter::empty())
            }
        } else {
            let mut seen_sorter = RunSorter::new(sort_spec.clone(), rc, storage);
            if let Some(sf) = seen_spill.as_ref() {
                let mut r = sf.reader()?;
                let mut i = 0usize;
                while let Some(row) = r.next_row()? {
                    if i.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    i += 1;
                    seen_sorter.push(row)?;
                }
            }
            Box::new(seen_sorter.finish()?)
        };
        let mut next_seen = seen_it.next().transpose()?;
        let mut new_seen = storage.create_spill_file().expect("spill support checked");
        let mut prev_cand: Option<Vec<Value>> = None;
        let mut batch_rows: Vec<Vec<Value>> = Vec::new();
        let mut batch_bytes = 0usize;
        let mut batch_mem = Reservation::new(rc);
        while let Some(cand) = cand_it.next().transpose()? {
            rc.check_cancel()?;
            if prev_cand.as_ref().is_some_and(|p| rows_sql_eq(p, &cand)) {
                continue;
            }
            while let Some(ref s) = next_seen {
                let ord = crate::spill::cmp_rows(s, &cand, &sort_spec);
                if ord == std::cmp::Ordering::Less {
                    new_seen.append_row(s)?;
                    next_seen = seen_it.next().transpose()?;
                } else {
                    break;
                }
            }
            let already = next_seen.as_ref().is_some_and(|s| rows_sql_eq(s, &cand));
            prev_cand = Some(cand.clone());
            if !already {
                new_seen.append_row(&cand)?;
                let rb = row_bytes(&cand);
                if !batch_rows.is_empty()
                    && (batch_rows.len() >= OUT_BATCH_ROWS
                        || batch_bytes.saturating_add(rb) >= OUT_BATCH_BYTES)
                {
                    out.push(&rows_to_batch(&batch_rows, &types))?;
                    batch_rows.clear();
                    batch_bytes = 0;
                    batch_mem.clear();
                }
                batch_mem.grow(rb)?;
                batch_bytes = batch_bytes.saturating_add(rb);
                batch_rows.push(cand);
                if batch_rows.len() >= OUT_BATCH_ROWS || batch_bytes >= OUT_BATCH_BYTES {
                    out.push(&rows_to_batch(&batch_rows, &types))?;
                    batch_rows.clear();
                    batch_bytes = 0;
                    batch_mem.clear();
                }
            }
        }
        let mut tail = 0usize;
        while let Some(s) = next_seen {
            if tail.is_multiple_of(256) {
                rc.check_cancel()?;
            }
            tail += 1;
            new_seen.append_row(&s)?;
            next_seen = seen_it.next().transpose()?;
        }
        if !batch_rows.is_empty() {
            out.push(&rows_to_batch(&batch_rows, &types))?;
            batch_rows.clear();
            batch_mem.clear();
        }
        new_seen.finish_write()?;
        *seen_spill = Some(new_seen);
        *seen_spill_sorted = true;
    }

    out.finish_spool()
}

fn rows_sql_eq(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| SqlSetKey(x.clone()) == SqlSetKey(y.clone()))
}
