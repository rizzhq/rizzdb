//! Shared spillable CTE spools (`CteSpool`, `CteSpoolBuilder`), RAII `Reservation`-owning
//! batch iterators (`SpillableBatchIter`), and materialized / recursive CTE evaluation.

use rizzdb_core::{FoldSet, FxMap};
use std::sync::Arc;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{Column, DataType, Result, ResultBatch, SqlSetKey, Value};
use rizzdb_txn::{OwnedSpillReader, SpillFile, SpillReader};

use crate::expr::Env;
use crate::spill::RunSorter;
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
                    peeked: None,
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

struct SpilledCteScan<'a> {
    _spool: Arc<CteSpool>,
    reader: SpillReader,
    peeked: Option<Vec<Value>>,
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
        match read_metered_spill_batch(
            || self.reader.next_row(),
            &mut self.peeked,
            &self.types,
            self.rc,
        ) {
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

/// Single-authority metered batch reader shared by [`SpilledCteScan`] and [`SpillableBatchIter`].
fn read_metered_spill_batch(
    mut next_row: impl FnMut() -> Result<Option<Vec<Value>>>,
    peeked: &mut Option<Vec<Value>>,
    types: &[DataType],
    rc: &dyn Resources,
) -> Result<Option<ResultBatch>> {
    let mut builder = crate::spill::MeteredBatchBuilder::new(types, rc);
    if let Some(row) = peeked.take() {
        rc.check_cancel()?;
        let ok = builder.try_push_row(&row)?;
        debug_assert!(
            ok,
            "first row in empty MeteredBatchBuilder must reserve or error"
        );
    }
    while !builder.is_full() {
        rc.check_cancel()?;
        let Some(row) = next_row()? else {
            break;
        };
        if !builder.try_push_row(&row)? {
            *peeked = Some(row);
            break;
        }
    }
    Ok(builder.finish())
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
        peeked: Option<Vec<Value>>,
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
                peeked,
                types,
                rc,
                done,
            } => {
                if *done {
                    return None;
                }
                match read_metered_spill_batch(|| reader.next_row(), peeked, types, *rc) {
                    Ok(Some(b)) => Some(Ok(b)),
                    Ok(None) => {
                        *done = true;
                        None
                    }
                    Err(e) => {
                        *done = true;
                        Some(Err(e))
                    }
                }
            }
        }
    }
}

/// Coalesces small batches into a [`CteSpool`] or [`SpillableBatchIter`], automatically spilling
/// to a VFS [`SpillFile`] when `Reservation::try_grow` refuses.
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

    pub(crate) fn spill_if_in_mem(&mut self) -> Result<()> {
        if matches!(self.state, BuilderState::InMem { .. })
            && self.held.bytes() > 0
            && let Some(mut sf) = self.storage.create_spill_file()
        {
            self.flush_in_mem_to_spill(&mut sf)?;
            self.held.shrink(self.held.bytes());
            self.state = BuilderState::Spilled { file: sf };
        }
        Ok(())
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
                        .saturating_mul(2)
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
                peeked: None,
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

pub(crate) type CteTables = FxMap<String, Arc<CteSpool>>;

/// Evaluates a list of materialized and/or recursive CTEs in declaration order, returning the
/// map of shared [`CteSpool`]s and their live [`Reservation`]s.
pub(crate) fn eval_ctes<'a>(
    ctes: &[PlannedCte],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<(CteTables, Vec<Reservation<'a>>)> {
    let mut tables: FxMap<String, Arc<CteSpool>> =
        env.cte_tables.as_deref().cloned().unwrap_or_default();
    let mut reservations: Vec<Reservation<'a>> = Vec::new();

    for cte in ctes {
        match cte {
            PlannedCte::Materialized { name, query } => {
                let cte_env = Env {
                    cte_tables: Some(crate::expr::EnvRef::Borrowed(&tables)),
                    ..env.clone()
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
                let (spool, held) = eval_one_recursive(
                    name,
                    *union_all,
                    anchor,
                    step,
                    &mut tables,
                    env.clone(),
                    storage,
                )?;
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
    tables: &mut FxMap<String, Arc<CteSpool>>,
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<(Arc<CteSpool>, Reservation<'a>)> {
    let mut seen: Option<FoldSet<Vec<SqlSetKey>>> =
        (!union_all).then(|| FoldSet::with_seed(env.rc.hash_seed()));
    let mut seen_held = Reservation::new(env.rc);
    let mut total = CteSpoolBuilder::new(env.rc, storage);
    let mut seen_spill: Option<SpillFile> = None;
    let mut seen_spill_sorted = false;

    let anchor_env = Env {
        cte_tables: Some(crate::expr::EnvRef::Borrowed(tables)),
        ..env.clone()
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
        &mut total,
        storage,
    )?;
    append_spool_to_builder(&working, &mut total, env.rc)?;

    let mut iterations = 0usize;
    while !working.is_empty() {
        env.rc.check_cancel()?;
        iterations += 1;
        if iterations > MAX_RECURSIVE_CTE_ITERATIONS {
            return Err(rizzdb_core::Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "recursive CTE {name:?} exceeded maximum iteration limit ({MAX_RECURSIVE_CTE_ITERATIONS})"
                ),
            });
        }
        if total.spilled_bytes() > MAX_RECURSIVE_SPILL_BYTES {
            return Err(rizzdb_core::Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "recursive CTE {name:?} exceeded maximum spill size ({MAX_RECURSIVE_SPILL_BYTES} bytes)"
                ),
            });
        }
        if !union_all && seen.is_none() {
            total.spill_if_in_mem()?;
        }
        tables.insert(name.to_owned(), Arc::clone(&working));
        let step_env = Env {
            cte_tables: Some(crate::expr::EnvRef::Borrowed(tables)),
            ..env.clone()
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
            &mut total,
            storage,
        )?;
        tables.remove(name);
        drop(working);
        drop(working_held);
        append_spool_to_builder(&next_working, &mut total, env.rc)?;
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
    seen: &mut Option<FoldSet<Vec<SqlSetKey>>>,
    seen_held: &mut Reservation<'_>,
    seen_spill: &mut Option<SpillFile>,
    seen_spill_sorted: &mut bool,
    total: &mut CteSpoolBuilder<'_>,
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
            push_batch_to_sorter(sorter, &b, 0, rc)?;
            return Ok(true);
        }
        if let Some(set) = seen.as_mut() {
            let mut keep = Vec::new();
            let mut spilled_mid_batch = false;
            let mut max_row_bytes = 0usize;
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
                max_row_bytes = max_row_bytes.max(bytes);
                if seen_held.try_grow(bytes)? {
                    set.insert(key);
                    keep.push(r);
                } else if storage.create_spill_file().is_some() {
                    // Flush existing `seen` set (and `total` if still in RAM) to disk so external
                    // sort/merge runs have the full query memory pool.
                    flush_seen_set_to_spill(
                        set,
                        seen_held,
                        seen_spill,
                        seen_spill_sorted,
                        total,
                        rc,
                        storage,
                    )?;
                    let types: Vec<DataType> = b.columns().iter().map(Column::data_type).collect();
                    let sort_spec: Vec<(usize, Order)> =
                        (0..types.len()).map(|i| (i, Order::Asc)).collect();
                    let mut sorter = RunSorter::new(sort_spec, rc, storage);
                    push_batch_to_sorter(&mut sorter, &b, r, rc)?;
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
            // Preserve enough QueryMemoryPool headroom for subsequent metered spool/scan batches
            // instead of letting the in-memory `seen` set exhaust the budget before spilling.
            let headroom = max_row_bytes
                .saturating_mul(2)
                .max(rc.scan_batch_headroom())
                .saturating_add(8192);
            if !spilled_mid_batch
                && rc.remaining_bytes().is_some_and(|rem| rem < headroom)
                && storage.create_spill_file().is_some()
            {
                flush_seen_set_to_spill(
                    set,
                    seen_held,
                    seen_spill,
                    seen_spill_sorted,
                    total,
                    rc,
                    storage,
                )?;
                spilled_mid_batch = true;
            }
            if spilled_mid_batch {
                *seen = None;
            }
            return Ok(true);
        }
        // Already in spilled-seen mode: push all rows into `RunSorter`.
        total.spill_if_in_mem()?;
        let types: Vec<DataType> = b.columns().iter().map(Column::data_type).collect();
        let sort_spec: Vec<(usize, Order)> = (0..types.len()).map(|i| (i, Order::Asc)).collect();
        let mut sorter = RunSorter::new(sort_spec, rc, storage);
        push_batch_to_sorter(&mut sorter, &b, 0, rc)?;
        raw_overflow = Some((types, sorter));
        Ok(true)
    })?;

    if let Some((types, cand_sorter)) = raw_overflow {
        total.spill_if_in_mem()?;
        out.spill_if_in_mem()?;
        merge_spilled_recursive_step(
            &types,
            cand_sorter,
            seen_spill,
            seen_spill_sorted,
            &mut out,
            rc,
            storage,
        )?;
    }

    out.finish_spool()
}

fn push_batch_to_sorter(
    sorter: &mut RunSorter<'_>,
    b: &ResultBatch,
    start_row: usize,
    rc: &dyn Resources,
) -> Result<()> {
    let batch_bytes = columns_bytes(b.columns(), b.len());
    for r in start_row..b.len() {
        let row: Vec<Value> = b.columns().iter().map(|c| c.get(r)).collect();
        sorter.push(row)?;
    }
    sorter.ensure_headroom(
        batch_bytes
            .max(rc.scan_batch_headroom())
            .saturating_add(8192),
    )
}

fn flush_seen_set_to_spill(
    set: &mut FoldSet<Vec<SqlSetKey>>,
    seen_held: &mut Reservation<'_>,
    seen_spill: &mut Option<SpillFile>,
    seen_spill_sorted: &mut bool,
    total: &mut CteSpoolBuilder<'_>,
    rc: &dyn Resources,
    storage: &dyn Storage,
) -> Result<()> {
    total.spill_if_in_mem()?;
    let mut sf = storage.create_spill_file().expect("spill support checked");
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
    Ok(())
}

fn merge_spilled_recursive_step<'a>(
    types: &[DataType],
    cand_sorter: RunSorter<'a>,
    seen_spill: &mut Option<SpillFile>,
    seen_spill_sorted: &mut bool,
    out: &mut CteSpoolBuilder<'_>,
    rc: &'a dyn Resources,
    storage: &'a dyn Storage,
) -> Result<()> {
    let sort_spec: Vec<(usize, Order)> = (0..types.len()).map(|i| (i, Order::Asc)).collect();
    // Force `cand_sorter` onto disk so its in-memory reservation does not starve `seen_sorter`
    // or `MeteredBatchBuilder` when rows are wide relative to `QueryMemoryPool`.
    let mut cand_it = cand_sorter.finish_on_disk()?;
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
        Box::new(seen_sorter.finish_on_disk()?)
    };
    let mut next_seen = seen_it.next().transpose()?;
    let mut new_seen = storage.create_spill_file().expect("spill support checked");
    let mut prev_cand: Option<Vec<Value>> = None;
    let mut out_builder = crate::spill::MeteredBatchBuilder::new(types, rc);
    while let Some(cand) = cand_it.next().transpose()? {
        rc.check_cancel()?;
        if prev_cand.as_ref().is_some_and(|p| rows_sql_eq(p, &cand)) {
            continue;
        }
        let mut seen_steps = 0usize;
        while let Some(ref s) = next_seen {
            if seen_steps.is_multiple_of(256) {
                rc.check_cancel()?;
            }
            seen_steps += 1;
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
            if !out_builder.try_push_row(&cand)? {
                if let Some(batch) = out_builder.finish() {
                    out.push(&batch)?;
                }
                out_builder = crate::spill::MeteredBatchBuilder::new(types, rc);
                let ok = out_builder.try_push_row(&cand)?;
                debug_assert!(
                    ok,
                    "first row in empty MeteredBatchBuilder must reserve or error"
                );
            }
            if out_builder.is_full() {
                if let Some(batch) = out_builder.finish() {
                    out.push(&batch)?;
                }
                out_builder = crate::spill::MeteredBatchBuilder::new(types, rc);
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
    if let Some(batch) = out_builder.finish() {
        out.push(&batch)?;
    }
    new_seen.finish_write()?;
    *seen_spill = Some(new_seen);
    *seen_spill_sorted = true;
    Ok(())
}

fn rows_sql_eq(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| SqlSetKey(x.clone()) == SqlSetKey(y.clone()))
}
