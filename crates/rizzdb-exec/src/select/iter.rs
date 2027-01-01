//! Pipeline iterators (`PointGet`, `Compiled`, `Input`, `UnionRows`, `Rows`, `Sorted`, `Emit`, `LateMaterializeIter`).

use super::*;

/// A read of primary-key points that is the whole statement: the filter only pins the
/// single-column key, and the outputs are read columns.
#[derive(Clone, Debug)]
pub(crate) struct PointGet {
    pub(super) points: Points,
    /// The key's type.
    pub(super) dt: DataType,
    /// The columns the outputs read, each once: the filter is the key, so it reads none.
    pub(super) read: Vec<ColumnId>,
    /// The position in `read` of each output.
    pub(super) outputs: Vec<usize>,
}

impl PointGet {
    /// The point read of `t` for `outputs` (columns remapped to read positions), unless a
    /// sort or `DISTINCT` (`ordered`) applies.
    pub(super) fn of(t: &TableSource, outputs: &[TypedExpr], ordered: bool) -> Option<Self> {
        let def = &t.def;
        if ordered || t.pk.is_none() || def.primary_key.len() != 1 || !t.scan.projs.is_empty() {
            return None;
        }
        let slot = t.slots.iter().position(|c| *c == def.primary_key[0])?;
        let points = t.facts.only_points(slot)?;
        let mut read = Vec::new();
        let outputs = outputs
            .iter()
            .map(|e| match e {
                TypedExpr::Column(b) if b.depth == 0 => {
                    let c = t.columns[b.slot.0];
                    Some(read.iter().position(|r| *r == c).unwrap_or_else(|| {
                        read.push(c);
                        read.len() - 1
                    }))
                }
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(Self {
            points,
            dt: def.columns[def.primary_key[0].index()].data_type,
            read,
            outputs,
        })
    }

    /// The output batch of the rows read, `None` when there is none.
    /// The output row of the read columns' values `row`.
    pub(super) fn emit_row(&self, row: &[Value], types: &[DataType]) -> Result<ResultBatch> {
        let mut cols = Vec::with_capacity(self.outputs.len());
        for (pos, t) in self.outputs.iter().zip(types) {
            let mut c = Column::with_capacity(*t, 1);
            c.try_push(&row[*pos]).map_err(|e| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: e.to_string(),
            })?;
            cols.push(c);
        }
        Ok(ResultBatch::new(cols))
    }

    pub(super) fn emit(&self, batch: Batch, types: &[DataType]) -> Result<Option<ResultBatch>> {
        if batch.row_ids.is_empty() {
            return Ok(None);
        }
        let mut input = batch.columns;
        if self.outputs.iter().copied().eq(0..input.len()) {
            // Each column read, once and in order: the batch is the output.
            return input
                .into_iter()
                .zip(types)
                .map(|(c, t)| declared(c, *t))
                .collect::<Result<_>>()
                .map(|cols| Some(ResultBatch::new(cols)));
        }
        let mut cols = Vec::with_capacity(self.outputs.len());
        for (i, (pos, t)) in self.outputs.iter().zip(types).enumerate() {
            // Moved out at its last use, else copied.
            let c = if self.outputs[i + 1..].contains(pos) {
                input[*pos].clone()
            } else {
                std::mem::replace(&mut input[*pos], Column::empty(DataType::Bool))
            };
            cols.push(declared(c, *t)?);
        }
        Ok(Some(ResultBatch::new(cols)))
    }
}

/// Streams a multi-key primary-key `IN (...)` lookup in bounded adaptive chunks (`ADR-0080`).
pub(super) struct PkPointsIter<'a> {
    pub(super) table: TableId,
    pub(super) point: &'a PointGet,
    pub(super) types: &'a [DataType],
    pub(super) storage: &'a dyn Storage,
    pub(super) rc: &'a dyn rizzdb_core::ctx::Resources,
    pub(super) keys: rizzdb_core::TrackedVec<Value>,
    pub(super) pos: usize,
    pub(super) chunker: crate::spill::AdaptiveChunker,
    pub(super) failed: bool,
}

impl Iterator for PkPointsIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        while self.pos < self.keys.len() {
            if let Err(e) = self.rc.check_cancel() {
                self.failed = true;
                return Some(Err(e));
            }
            let take = self.chunker.chunk_size().max(1);
            let end = self.pos.saturating_add(take).min(self.keys.len());
            let slice = &self.keys[self.pos..end];
            self.pos = end;
            let batch = match self.storage.pk_points(self.table, slice, &self.point.read) {
                Ok(b) => b,
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            };
            if batch.row_ids.is_empty() {
                self.chunker.observe_empty(self.rc);
                continue;
            }
            let rows = batch.row_ids.len();
            let bytes = rizzdb_core::query_memory::batch_bytes(&batch);
            self.chunker.observe_batch(rows, bytes, self.rc);
            match self.point.emit(batch, self.types) {
                Ok(Some(rb)) => return Some(Ok(rb)),
                Ok(None) => continue,
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
        }
        None
    }
}

/// The compiled filter and outputs of a plan.
#[derive(Debug)]
pub(super) struct Compiled {
    pub(super) filter: Option<Arc<CompiledExpr>>,
    pub(super) outputs: Vec<Arc<CompiledExpr>>,
}

impl Compiled {
    /// Compiles with each parameter `NULL`, or `None` when an expression has no compiled form.
    pub(super) fn new(filter: Option<&TypedExpr>, outputs: &[TypedExpr]) -> Result<Option<Self>> {
        let compile = |e: &TypedExpr, as_filter: bool| -> Result<Option<Arc<CompiledExpr>>> {
            let run = |expr: &TypedExpr| {
                if as_filter {
                    crate::vector::compile_typed_filter(expr)
                } else {
                    compile_typed_expr(expr)
                }
            };
            if has_params(e) {
                let mut e = e.clone();
                bind_params(&mut e, None)?;
                Ok(run(&e).map(Arc::new))
            } else {
                Ok(run(e).map(Arc::new))
            }
        };
        let filter = match filter {
            Some(f) => match compile(f, true)? {
                Some(c) => Some(c),
                None => return Ok(None),
            },
            None => None,
        };
        let mut out = Vec::with_capacity(outputs.len());
        for e in outputs {
            match compile(e, false)? {
                Some(c) => out.push(c),
                None => return Ok(None),
            }
        }
        Ok(Some(Self {
            filter,
            outputs: out,
        }))
    }
}

pub(super) fn has_params(e: &TypedExpr) -> bool {
    let mut found = false;
    walk(e, |n| found |= matches!(n, TypedExpr::Param { .. }));
    found
}

/// Replaces each parameter (numbered from 1) by its value, or by `NULL` without `params`.
pub(crate) fn bind_params(e: &mut TypedExpr, params: Option<&[Value]>) -> Result<()> {
    if let TypedExpr::Param { index, ty } = e {
        let v = match params {
            None => Value::Null,
            Some(p) => {
                p.get(index.wrapping_sub(1))
                    .cloned()
                    .ok_or_else(|| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!("no value for parameter ${index}"),
                    })?
            }
        };
        let ty = match DataType::of_literal(&v) {
            Some(dt) => ExprType::Known(dt),
            None => *ty,
        };
        *e = TypedExpr::Literal(v, ty);
        return Ok(());
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = bind_params(c, params);
        }
    });
    res
}

/// Points column references at their position among the `read` slots.
/// Replaces each scalar JSON-path read of a table column in `e` by a column at slot
/// `base + k`, `k` the read's position in `projs` (added when new).
pub(super) fn json_projs(
    e: &mut TypedExpr,
    base: usize,
    slots: &[ColumnId],
    projs: &mut Vec<rizzdb_core::JsonPathProj>,
) {
    if let Some((slot, path, target)) = crate::access::json_path(e)
        && let Some(&column) = slots.get(slot)
    {
        let proj = rizzdb_core::JsonPathProj {
            column,
            path,
            target_type: target,
        };
        let k = match projs
            .iter()
            .position(|p| p.column == proj.column && p.path == proj.path && p.target_type == target)
        {
            Some(k) => k,
            None => {
                projs.push(proj);
                projs.len() - 1
            }
        };
        *e = TypedExpr::Column(rizzdb_sql::ColumnBinding {
            scope: rizzdb_sql::ScopeId(0),
            slot: SlotId(base + k),
            depth: 0,
            data_type: target,
        });
        return;
    }
    e.for_each_child_mut(|c| json_projs(c, base, slots, projs));
}

pub(super) fn remap(e: &mut TypedExpr, read: &[usize]) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
        && let Ok(pos) = read.binary_search(&b.slot.0)
    {
        b.slot = SlotId(pos);
    }
    e.for_each_child_mut(|c| remap(c, read));
}

pub(super) enum Input<'a> {
    OneRow(bool),
    Table(Batches<'a>),
    Join(Box<crate::join::Joined<'a>>),
    /// Batches of output rows of another plan.
    Derived(Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>),
}

impl Iterator for Input<'_> {
    type Item = Result<ResultBatch>;

    /// The next non-empty batch of the read columns (one `NULL` column when none is read).
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Input::OneRow(left) => std::mem::take(left).then(|| Ok(nulls(1))),
            Input::Join(j) => j.next(),
            Input::Derived(d) => loop {
                match d.next()? {
                    Ok(b) if b.is_empty() => {}
                    other => return Some(other),
                }
            },
            Input::Table(batches) => loop {
                let batch: Batch = match batches.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                let n = batch.row_ids.len();
                if n == 0 {
                    continue;
                }
                if batch.columns.is_empty() {
                    return Some(Ok(nulls(n)));
                }
                return Some(Ok(ResultBatch::new(batch.columns)));
            },
        }
    }
}

/// The rows of a union's arms, one arm after the other.
pub(super) struct UnionRows<'a> {
    pub(super) arms: &'a [crate::subquery::Statement],
    pub(super) distinct_arms: usize,
    pub(super) next: usize,
    pub(super) current: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
    pub(super) env: Env<'a>,
    pub(super) storage: &'a dyn Storage,
    pub(super) seen: FoldSet<Vec<SqlSetKey>>,
    pub(super) held: Reservation<'a>,
    pub(super) max_batch_bytes: usize,
    pub(super) spilled: Option<crate::spill::SpilledDistinctIter<'a>>,
}

/// Evaluates a left-to-right chain of `UNION | INTERSECT | EXCEPT [ALL]` arms via the spilling
/// set-op executor in [`crate::set_op`].
pub(super) fn open_set_op_rows<'a>(
    arms: &'a [crate::subquery::Statement],
    ops: &'a [(rizzdb_sql::SetOp, bool)],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
    crate::set_op::open_set_op_rows(arms, ops, env, storage)
}

impl Iterator for UnionRows<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sp) = &mut self.spilled {
                match sp.next() {
                    Some(item) => return Some(item),
                    None => {
                        self.spilled = None;
                        continue;
                    }
                }
            }
            if self.current.is_none() {
                let arm = self.arms.get(self.next)?;
                self.next += 1;
                match arm.run(self.env.clone(), self.storage) {
                    Ok(rows) => self.current = Some(rows),
                    Err(e) => return Some(Err(e)),
                }
            }
            let batch = match self.current.as_mut().and_then(Iterator::next) {
                Some(Ok(b)) => b,
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    self.current = None;
                    continue;
                }
            };
            if self.next > self.distinct_arms {
                return Some(Ok(batch));
            }
            match self.distinct(batch) {
                Ok(Some(b)) => return Some(Ok(b)),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl UnionRows<'_> {
    pub(super) fn start_spill(
        &mut self,
        types: Vec<DataType>,
        buffered_batch: Option<(&ResultBatch, usize)>,
    ) -> Result<()> {
        let visible = types.len();
        let emitted_keys = std::mem::take(&mut self.seen);
        self.held.clear();

        // Drain remaining batches of the distinct arms (leaving trailing UNION ALL arms
        // intact for normal streaming once `spilled` finishes).
        let arms = self.arms;
        let distinct_arms = self.distinct_arms;
        let env = self.env.clone();
        let storage = self.storage;
        let next_arm = &mut self.next;
        let current_arm = &mut self.current;
        let mut remaining = std::iter::from_fn(|| {
            loop {
                if current_arm.is_none() {
                    if *next_arm >= distinct_arms {
                        return None;
                    }
                    let arm = &arms[*next_arm];
                    *next_arm += 1;
                    match arm.run(env.clone(), storage) {
                        Ok(rows) => *current_arm = Some(rows),
                        Err(e) => return Some(Err(e)),
                    }
                }
                match current_arm.as_mut().and_then(Iterator::next) {
                    Some(item) => return Some(item),
                    None => *current_arm = None,
                }
            }
        });
        let sp = crate::spill::SpilledDistinctIter::new(
            visible,
            types,
            emitted_keys,
            buffered_batch,
            &mut remaining,
            self.env.rc,
            self.storage,
        )?;
        self.spilled = Some(sp);
        Ok(())
    }

    /// The rows of `batch` not seen before, spilling to partitioned hash distinct if `seen`
    /// exceeds the query memory budget.
    pub(super) fn distinct(&mut self, batch: ResultBatch) -> Result<Option<ResultBatch>> {
        self.max_batch_bytes = self
            .max_batch_bytes
            .max(columns_bytes(batch.columns(), batch.len()));
        let mut new = Vec::new();
        for i in 0..batch.len() {
            let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
            let key: Vec<SqlSetKey> = row.iter().cloned().map(SqlSetKey).collect();
            if self.seen.contains(&key) {
                continue;
            }
            let bytes = row_bytes(&row);
            if self.held.try_grow(bytes)? {
                self.seen.insert(key);
                new.push(i);
                continue;
            }
            if !self.seen.is_empty() && self.storage.create_spill_file().is_some() {
                let types: Vec<DataType> = batch.columns().iter().map(Column::data_type).collect();
                self.start_spill(types, Some((&batch, i)))?;
                break;
            }
            self.held.grow(bytes)?;
            self.seen.insert(key);
            new.push(i);
        }
        if self.spilled.is_none()
            && !self.seen.is_empty()
            && self.storage.create_spill_file().is_some()
            && self.env.rc.remaining_bytes().is_some_and(|rem| {
                rem < self
                    .max_batch_bytes
                    .max(self.env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            let types: Vec<DataType> = batch.columns().iter().map(Column::data_type).collect();
            self.start_spill(types, None)?;
        }
        Ok(match new.len() {
            0 => None,
            n if n == batch.len() => Some(batch),
            _ => Some(ResultBatch::new(
                batch.columns().iter().map(|c| c.gather(&new)).collect(),
            )),
        })
    }
}

pub(super) fn nulls(n: usize) -> ResultBatch {
    let mut c = Column::with_capacity(DataType::Bool, n);
    for _ in 0..n {
        c.push_null();
    }
    ResultBatch::new(vec![c])
}

/// Chunked projection state for metered batches whose output expressions may amplify row width
/// (e.g. `repeat(...)`, `||`, JSON/array constructors, or wide literals). Evaluates rows into a
/// [`crate::spill::MeteredBatchBuilder`] so a multi-row narrow scan batch never materializes an
/// oversized projected column in one allocation.
pub(super) struct PendingProjection {
    batch: Option<ResultBatch>,
    out_types: Vec<DataType>,
    has_volatile: bool,
    offset: usize,
    pending_row: Option<Vec<Value>>,
    max_row_bytes: usize,
}

impl PendingProjection {
    pub(super) fn new(batch: ResultBatch, c: &Compiled) -> Self {
        let out_types = c
            .outputs
            .iter()
            .map(|e| match &**e {
                CompiledExpr::Col { idx, .. } => batch.columns()[*idx].data_type(),
                _ => e.data_type(),
            })
            .collect();
        Self {
            batch: Some(batch),
            out_types,
            has_volatile: compiled_has_volatile(c),
            offset: 0,
            pending_row: None,
            max_row_bytes: 0,
        }
    }

    pub(super) fn is_done(&self) -> bool {
        self.pending_row.is_none() && self.batch.as_ref().is_none_or(|b| self.offset >= b.len())
    }

    pub(super) fn next_chunk(
        &mut self,
        c: &Compiled,
        env: &Env<'_>,
    ) -> Result<Option<ResultBatch>> {
        if self.is_done() {
            return Ok(None);
        }
        let mut out = crate::spill::MeteredBatchBuilder::new(&self.out_types, env.rc);
        if let Some(row) = self.pending_row.take() {
            self.max_row_bytes = self.max_row_bytes.max(row_bytes(&row));
            let pushed = out.try_push_row(&row)?;
            debug_assert!(
                pushed,
                "first row in empty MeteredBatchBuilder must push or err"
            );
        }
        let mut row_buf: Vec<Value> = self
            .batch
            .as_ref()
            .map_or_else(Vec::new, |b| Vec::with_capacity(b.columns().len()));
        if let Some(batch) = self.batch.as_ref() {
            while self.offset < batch.len() {
                if out.len() > 0 {
                    if out.is_full() {
                        break;
                    }
                    let headroom = self.max_row_bytes.saturating_mul(2).max(4096);
                    if env.rc.remaining_bytes().is_some_and(|rem| rem < headroom) {
                        break;
                    }
                }
                if self.offset & 255 == 0 {
                    env.rc.check_cancel()?;
                }
                // Only retry on OOM when `out` is non-empty AND no output is volatile (so
                // `nextval`/`random` can never execute twice), and run inside `SpeculativeGuard`
                // so a caught `MemoryBudgetExceeded` does not permanently latch `Account::exceeded`.
                let can_retry = out.len() > 0 && !self.has_volatile;
                let eval_res = {
                    let _spec = can_retry.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
                    eval_compiled_outputs(c, batch, self.offset, &mut row_buf, env)
                };
                match eval_res {
                    Ok(out_row) => {
                        self.max_row_bytes = self.max_row_bytes.max(row_bytes(&out_row));
                        if out.try_push_row(&out_row)? {
                            self.offset += 1;
                        } else {
                            self.offset += 1;
                            self.pending_row = Some(out_row);
                            break;
                        }
                    }
                    Err(Error::MemoryBudgetExceeded { .. }) if can_retry => {
                        // Flush accumulated rows first so this row retries with full headroom.
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            if self.offset >= batch.len() {
                self.batch = None;
                self.offset = 0;
            }
        }
        Ok(out.finish())
    }
}

/// Returns `true` when any compiled output expression contains a volatile function (`nextval`,
/// `random`, etc.), disabling speculative OOM retries that would re-evaluate side effects.
fn compiled_has_volatile(c: &Compiled) -> bool {
    let mut stack: Vec<&CompiledExpr> = c.outputs.iter().map(Arc::as_ref).collect();
    while let Some(cur) = stack.pop() {
        match cur {
            CompiledExpr::Row { expr, .. } => {
                let mut found = false;
                walk(expr, |n| {
                    if let TypedExpr::Func { name, .. } = n
                        && rizzdb_sql::is_volatile_func(name)
                    {
                        found = true;
                    }
                });
                if found {
                    return true;
                }
            }
            CompiledExpr::Col { .. }
            | CompiledExpr::Lit { .. }
            | CompiledExpr::InTextLits { .. }
            | CompiledExpr::InIntLits { .. }
            | CompiledExpr::CaseTextToIntLut { .. }
            | CompiledExpr::CaseIntBands { .. }
            | CompiledExpr::InitPlan { .. } => {}
            CompiledExpr::BinOp { lhs, rhs, .. }
            | CompiledExpr::Cmp { lhs, rhs, .. }
            | CompiledExpr::And(lhs, rhs)
            | CompiledExpr::Or(lhs, rhs) => {
                stack.push(lhs);
                stack.push(rhs);
            }
            CompiledExpr::Neg { expr, .. }
            | CompiledExpr::Not(expr)
            | CompiledExpr::IsNull(expr)
            | CompiledExpr::LikeConst { expr, .. }
            | CompiledExpr::IntToFloat(expr) => stack.push(expr),
            CompiledExpr::CaseCond {
                branches,
                else_expr,
                ..
            } => {
                for (w, t) in branches {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(e) = else_expr {
                    stack.push(e);
                }
            }
            CompiledExpr::CaseSimple {
                operand,
                branches,
                else_expr,
                ..
            } => {
                stack.push(operand);
                for (w, t) in branches {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(e) = else_expr {
                    stack.push(e);
                }
            }
        }
    }
    false
}

/// Returns `true` when any compiled output expression can amplify narrow input rows into much
/// wider output values (per-row computed functions/casts/operators or wide literals).
pub(super) fn compiled_may_amplify(c: &Compiled) -> bool {
    let mut stack: Vec<&CompiledExpr> = c.outputs.iter().map(Arc::as_ref).collect();
    while let Some(cur) = stack.pop() {
        match cur {
            CompiledExpr::Row { .. } | CompiledExpr::InitPlan { .. } => return true,
            CompiledExpr::Lit { val, .. } if value_bytes(val) >= 512 => return true,
            CompiledExpr::Col { .. }
            | CompiledExpr::Lit { .. }
            | CompiledExpr::InTextLits { .. }
            | CompiledExpr::InIntLits { .. }
            | CompiledExpr::CaseTextToIntLut { .. }
            | CompiledExpr::CaseIntBands { .. } => {}
            CompiledExpr::BinOp { lhs, rhs, .. }
            | CompiledExpr::Cmp { lhs, rhs, .. }
            | CompiledExpr::And(lhs, rhs)
            | CompiledExpr::Or(lhs, rhs) => {
                stack.push(lhs);
                stack.push(rhs);
            }
            CompiledExpr::Neg { expr, .. }
            | CompiledExpr::Not(expr)
            | CompiledExpr::IsNull(expr)
            | CompiledExpr::LikeConst { expr, .. }
            | CompiledExpr::IntToFloat(expr) => stack.push(expr),
            CompiledExpr::CaseCond {
                branches,
                else_expr,
                ..
            } => {
                for (w, t) in branches {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(e) = else_expr {
                    stack.push(e);
                }
            }
            CompiledExpr::CaseSimple {
                operand,
                branches,
                else_expr,
                ..
            } => {
                stack.push(operand);
                for (w, t) in branches {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(e) = else_expr {
                    stack.push(e);
                }
            }
        }
    }
    false
}

fn eval_compiled_outputs(
    c: &Compiled,
    batch: &ResultBatch,
    row_idx: usize,
    row_buf: &mut Vec<Value>,
    env: &Env<'_>,
) -> Result<Vec<Value>> {
    let cols = batch.columns();
    let mut row_populated = false;
    let mut one_row_batch: Option<ResultBatch> = None;
    let mut out_row = Vec::with_capacity(c.outputs.len());
    for e in &c.outputs {
        let v = match &**e {
            CompiledExpr::Col { idx, .. } => cols[*idx].get(row_idx),
            CompiledExpr::Lit { val, .. } => val.clone(),
            CompiledExpr::Row { expr, dt } => {
                if !row_populated {
                    row_buf.clear();
                    row_buf.extend(cols.iter().map(|col| col.get(row_idx)));
                    row_populated = true;
                }
                let mut v = eval_row(expr, row_buf, &[], env)?;
                if v != Value::Null && !dt.admits(&v) {
                    v = v.coerce_to_type(*dt)?;
                }
                v
            }
            other => {
                let single = one_row_batch.get_or_insert_with(|| {
                    ResultBatch::new(cols.iter().map(|col| col.gather(&[row_idx])).collect())
                });
                eval_column(other, single, env)?.get(0)
            }
        };
        out_row.push(v);
    }
    Ok(out_row)
}

/// Filtered and projected batches, distinct when the plan asks, in input order.
pub(crate) struct Rows<'a> {
    pub(super) visible: usize,
    pub(super) distinct: bool,
    pub(super) compiled: Arc<Compiled>,
    pub(super) env: Env<'a>,
    pub(super) storage: &'a dyn Storage,
    pub(super) input: Input<'a>,
    pub(super) pending_proj: Option<PendingProjection>,
    pub(super) seen: FoldSet<Vec<SqlSetKey>>,
    pub(super) held: Reservation<'a>,
    pub(super) max_batch_bytes: usize,
    pub(super) spilled: Option<crate::spill::SpilledDistinctIter<'a>>,
}

impl Iterator for Rows<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sp) = &mut self.spilled {
                return sp.next();
            }
            let out = if self.pending_proj.is_some() {
                match self.next_pending_chunk() {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                let input = match self.input.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                match self.project_input(input) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            };
            match self.apply_distinct(out) {
                Ok(None) => {}
                Ok(Some(b)) => return Some(Ok(b)),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl Rows<'_> {
    fn next_pending_chunk(&mut self) -> Result<Option<ResultBatch>> {
        let Some(pending) = &mut self.pending_proj else {
            return Ok(None);
        };
        let chunk = pending.next_chunk(&self.compiled, &self.env)?;
        if pending.is_done() {
            self.pending_proj = None;
        }
        Ok(chunk)
    }

    pub(super) fn start_spill(
        &mut self,
        types: Vec<DataType>,
        buffered_batch: Option<(&ResultBatch, usize)>,
    ) -> Result<()> {
        let emitted_keys = std::mem::take(&mut self.seen);
        self.held.clear();

        let compiled = Arc::clone(&self.compiled);
        let env = self.env.clone();
        let input_iter = &mut self.input;
        let mut pending = self.pending_proj.take();
        let may_amplify = env.rc.metered() && compiled_may_amplify(&compiled);
        let mut remaining = std::iter::from_fn(|| {
            loop {
                if let Some(p) = &mut pending {
                    match p.next_chunk(&compiled, &env) {
                        Ok(Some(chunk)) => {
                            if p.is_done() {
                                pending = None;
                            }
                            return Some(Ok(chunk));
                        }
                        Ok(None) => {
                            pending = None;
                            continue;
                        }
                        Err(e) => return Some(Err(e)),
                    }
                }
                let raw = match input_iter.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                if let Err(e) = env.rc.check_cancel() {
                    return Some(Err(e));
                }
                let filtered = match compiled.filter.as_deref() {
                    Some(f) => match filter_batch(raw, f, &env) {
                        Ok(Some(b)) => b,
                        Ok(None) => continue,
                        Err(e) => return Some(Err(e)),
                    },
                    None => raw,
                };
                if may_amplify && filtered.len() > 1 {
                    pending = Some(PendingProjection::new(filtered, &compiled));
                    continue;
                }
                return Some(project(&compiled, filtered, &env));
            }
        });
        let sp = crate::spill::SpilledDistinctIter::new(
            self.visible,
            types,
            emitted_keys,
            buffered_batch,
            &mut remaining,
            self.env.rc,
            self.storage,
        )?;
        self.spilled = Some(sp);
        Ok(())
    }

    fn project_input(&mut self, input: ResultBatch) -> Result<Option<ResultBatch>> {
        self.env.rc.check_cancel()?;
        self.max_batch_bytes = self
            .max_batch_bytes
            .max(columns_bytes(input.columns(), input.len()));
        let c = &*self.compiled;
        let batch = match c.filter.as_deref() {
            Some(f) => match filter_batch(input, f, &self.env)? {
                Some(b) => b,
                None => return Ok(None),
            },
            None => input,
        };
        if self.env.rc.metered() && batch.len() > 1 && compiled_may_amplify(c) {
            self.pending_proj = Some(PendingProjection::new(batch, c));
            return self.next_pending_chunk();
        }
        Ok(Some(project(c, batch, &self.env)?))
    }

    fn apply_distinct(&mut self, out: ResultBatch) -> Result<Option<ResultBatch>> {
        self.max_batch_bytes = self
            .max_batch_bytes
            .max(columns_bytes(out.columns(), out.len()));
        if !self.distinct {
            return Ok(Some(out));
        }
        let mut new = Vec::new();
        for i in 0..out.len() {
            let row: Vec<Value> = out.columns()[..self.visible]
                .iter()
                .map(|c| c.get(i))
                .collect();
            let key: Vec<SqlSetKey> = row.iter().cloned().map(SqlSetKey).collect();
            if self.seen.contains(&key) {
                continue;
            }
            let bytes = row_bytes(&row);
            if self.held.try_grow(bytes)? {
                self.seen.insert(key);
                new.push(i);
                continue;
            }
            if !self.seen.is_empty() && self.storage.create_spill_file().is_some() {
                let types: Vec<DataType> = out.columns().iter().map(Column::data_type).collect();
                self.start_spill(types, Some((&out, i)))?;
                break;
            }
            self.held.grow(bytes)?;
            self.seen.insert(key);
            new.push(i);
        }
        if self.spilled.is_none()
            && !self.seen.is_empty()
            && self.storage.create_spill_file().is_some()
            && self.env.rc.remaining_bytes().is_some_and(|rem| {
                rem < self
                    .max_batch_bytes
                    .max(self.env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            let types: Vec<DataType> = out.columns().iter().map(Column::data_type).collect();
            self.start_spill(types, None)?;
        }
        Ok(match new.len() {
            0 => None,
            n if n == out.len() => Some(out),
            _ => Some(ResultBatch::new(
                out.columns().iter().map(|c| c.gather(&new)).collect(),
            )),
        })
    }
}

/// The compiled outputs `c` of the input rows `batch`.
pub(super) fn project(c: &Compiled, batch: ResultBatch, env: &Env<'_>) -> Result<ResultBatch> {
    let mut cols = Vec::with_capacity(c.outputs.len());
    for e in &c.outputs {
        cols.push(match &**e {
            // Taken from the input below.
            CompiledExpr::Col { dt, .. } => Column::empty(*dt),
            e => eval_column(e, &batch, env)?,
        });
    }
    // A column the outputs name is moved out of the input at its last use, else copied.
    let mut input = batch.into_columns();
    for (i, e) in c.outputs.iter().enumerate() {
        if let CompiledExpr::Col { idx, .. } = &**e {
            let later = c.outputs[i + 1..]
                .iter()
                .any(|l| matches!(&**l, CompiledExpr::Col { idx: j, .. } if j == idx));
            cols[i] = if later {
                input[*idx].clone()
            } else {
                std::mem::replace(&mut input[*idx], Column::empty(DataType::Bool))
            };
        }
    }
    Ok(ResultBatch::new(cols))
}

pub(super) fn row_bytes(row: &[Value]) -> usize {
    row.iter().map(value_bytes).sum::<usize>() + 24
}

/// Every row of its input, sorted by the plan's keys (a stable sort keeps input order among
/// equal keys, spilling sorted runs to disk when exceeding the memory budget; ADR-0080), in
/// batches of the visible columns.
pub(super) struct Sorted<'a> {
    pub(super) rows: crate::spill::SortedRowIter<'a>,
    pub(super) types: Vec<DataType>,
    pub(super) rc: &'a dyn rizzdb_core::ctx::Resources,
    pub(super) pending_row: Option<Vec<Value>>,
}

pub(super) fn build_sorted_iter<'a>(
    input: Rows<'a>,
    plan: &'a SelectPlan,
    keep: Option<usize>,
    storage: &'a dyn Storage,
) -> Result<(crate::spill::SortedRowIter<'a>, Vec<DataType>)> {
    let rc = input.env.rc;
    let mut sorter = crate::spill::RunSorter::new_bounded(plan.sort.clone(), keep, rc, storage);
    let mut types = Vec::new();
    let mut max_batch_bytes = 0usize;
    for batch in input {
        let batch = batch?;
        max_batch_bytes = max_batch_bytes.max(columns_bytes(batch.columns(), batch.len()));
        if types.is_empty() {
            types = batch.columns()[..plan.visible]
                .iter()
                .map(Column::data_type)
                .collect();
        }
        sorter.push_batch(&batch)?;
        drop(batch);
        sorter.ensure_headroom(crate::spill::sort_upstream_headroom(max_batch_bytes, rc))?;
    }
    let rows = sorter.finish()?;
    Ok((rows, types))
}

impl<'a> Sorted<'a> {
    pub(super) fn new(
        input: Rows<'a>,
        plan: &'a SelectPlan,
        keep: Option<usize>,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let rc = input.env.rc;
        let (rows, types) = build_sorted_iter(input, plan, keep, storage)?;
        Ok(Self {
            rows,
            types,
            rc,
            pending_row: None,
        })
    }
}

impl Iterator for Sorted<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut out = crate::spill::MeteredBatchBuilder::new(&self.types, self.rc);
        while !out.is_full() {
            let row = match self.pending_row.take() {
                Some(r) => r,
                None => match self.rows.next() {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => break,
                },
            };
            let payload_bytes: usize = row.iter().map(rizzdb_core::query_memory::value_bytes).sum();
            match out.try_reserve(payload_bytes) {
                Ok(true) => {}
                Ok(false) => {
                    self.pending_row = Some(row);
                    break;
                }
                Err(e) => return Some(Err(e)),
            }
            if let Err(e) = out.push_row(&row) {
                return Some(Err(e));
            }
        }
        out.finish().map(Ok)
    }
}

/// The order of two values of one sort key: `NULL` by the key's `NULLS` placement, others
/// by SQL comparison.
pub(crate) fn cmp_order(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) if order.nulls_first() => Ordering::Less,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) if order.nulls_first() => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (x, y) => {
            let ord = x.sql_cmp_mixed(y).ok().flatten().unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
    }
}

/// The visible columns, in their declared types, of the rows after the offset, up to the
/// limit.
pub(super) struct Emit<'a> {
    pub(super) rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    pub(super) skip: usize,
    pub(super) left: Option<usize>,
    pub(super) types: &'a [DataType],
}

impl Iterator for Emit<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.left == Some(0) {
                return None;
            }
            let batch = match self.rows.next()? {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            let n = batch.len();
            let from = self.skip.min(n);
            self.skip -= from;
            let to = match &mut self.left {
                Some(left) => {
                    let to = n.min(from + *left);
                    *left -= to - from;
                    to
                }
                None => n,
            };
            if from == to {
                continue;
            }
            let keep: Option<Vec<usize>> = (from > 0 || to < n).then(|| (from..to).collect());
            let mut cols = Vec::with_capacity(self.types.len());
            for (c, t) in batch.into_columns().into_iter().zip(self.types) {
                let c = match &keep {
                    Some(k) => c.gather(k),
                    None => c,
                };
                match declared(c, *t) {
                    Ok(c) => cols.push(c),
                    Err(e) => return Some(Err(e)),
                }
            }
            return Some(Ok(ResultBatch::new(cols)));
        }
    }
}

/// `c` as a column of type `t`.
pub(super) fn declared(c: Column, t: DataType) -> Result<Column> {
    if c.data_type() == t {
        return Ok(c);
    }
    let mut out = Column::with_capacity(t, c.len());
    for i in 0..c.len() {
        out.try_push(&c.get(i)).map_err(|e| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: e.to_string(),
        })?;
    }
    Ok(out)
}

/// The batches of an ordered read of `t` that keeps the rows `filter` holds for, one per
/// range of `ranges` (of the primary key, or of ordered index `index`).
#[allow(clippy::too_many_arguments)]
pub(super) fn stop_read(
    t: &TableSource,
    index: rizzdb_core::IndexId,
    ranges: &[rizzdb_core::KeyRange],
    stop: &crate::access::Stop,
    columns: &[ColumnId],
    filter: Option<&TypedExpr>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<Batch>>> {
    // The columns the filter reads, at their positions among `t.columns` and then the scan's
    // JSON-path reads.
    let base = t.columns.len();
    let mut used = vec![false; base + t.scan.projs.len()];
    if let Some(filter) = filter {
        walk(filter, |n| {
            if let TypedExpr::Column(b) = n
                && b.depth == 0
                && let Some(u) = used.get_mut(b.slot.0)
            {
                *u = true;
            }
        });
    }
    let mut predicate_columns: Vec<ColumnId> = t
        .columns
        .iter()
        .zip(&used)
        .filter(|(_, u)| **u)
        .map(|(c, _)| *c)
        .collect();
    for (p, _) in t.scan.projs.iter().zip(&used[base..]).filter(|(_, u)| **u) {
        if !predicate_columns.contains(&p.column) {
            predicate_columns.push(p.column);
        }
    }
    let fallback_safe = filter.is_some()
        || ranges.iter().all(|r| {
            matches!(r.lower, std::ops::Bound::Unbounded)
                && matches!(r.upper, std::ops::Bound::Unbounded)
        });
    let max_walk = if !fallback_safe {
        None
    } else {
        match &stop.prefilter {
            Some(crate::access::Prefilter::Rows(set, _, _)) => Some(
                usize::try_from(set.len())
                    .unwrap_or(usize::MAX)
                    .saturating_mul(2)
                    .max(65_536),
            ),
            Some(crate::access::Prefilter::Bitmap(..)) => {
                Some(stop.n.saturating_mul(64).max(65_536))
            }
            None => Some(stop.n.saturating_mul(32).max(4_096)),
        }
    };
    let cut = crate::storage::Cut {
        reverse: stop.reverse,
        n: stop.n,
        tie: stop.tie.clone(),
        prefilter: stop.prefilter.as_ref().map(|p| match p {
            crate::access::Prefilter::Bitmap(s, _) => rizzdb_txn::Prefilter::Bitmap(s),
            crate::access::Prefilter::Rows(set, _, _) => rizzdb_txn::Prefilter::Rows(set),
        }),
        exact: matches!(
            stop.prefilter,
            Some(
                crate::access::Prefilter::Bitmap(_, true)
                    | crate::access::Prefilter::Rows(_, _, true)
            )
        ),
        max_walk,
    };
    let failed = std::cell::Cell::new(None);
    let mut values = vec![Value::Null; used.len()];
    let mut predicate = |row: &rizzdb_core::Row| {
        let Some(filter) = filter else {
            return true;
        };
        // After an error (a cancel among them), every row passes: the read reaches its count
        // and ends, and the error is returned in place of its rows.
        if let Some(e) = failed.take() {
            failed.set(Some(e));
            return true;
        }
        for (i, c) in t.columns.iter().enumerate() {
            if used[i] {
                values[i] = row.slot(&t.def, *c).clone();
            }
        }
        for (k, p) in t.scan.projs.iter().enumerate() {
            if used[base + k] {
                values[base + k] = p.eval(row.slot(&t.def, p.column)).unwrap_or(Value::Null);
            }
        }
        match crate::expr::eval_row(filter, &values, &[], env) {
            Ok(v) => matches!(v, Value::Bool(true)),
            Err(e) => {
                failed.set(Some(e));
                true
            }
        }
    };
    let mut out = Vec::with_capacity(ranges.len());
    for range in ranges {
        env.rc.check_cancel()?;
        if range.is_empty() {
            continue;
        }
        let Some(batch) = storage.ordered_filter_limit(
            t.table,
            index,
            range,
            &cut,
            &predicate_columns,
            columns,
            &mut predicate,
        )?
        else {
            if let Some(e) = failed.take() {
                return Err(e);
            }
            return Ok(None);
        };
        if let Some(e) = failed.take() {
            return Err(e);
        }
        out.push(batch);
    }
    Ok(Some(out))
}

/// `batches`, each charged to `rc`'s memory pool while it is handed out: a read whose batch
/// does not fit fails, though the filter may keep none of its rows.
pub(super) fn charged<'a>(
    batches: Batches<'a>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
) -> Batches<'a> {
    Box::new(batches.map(move |b| {
        let b = b?;
        let bytes = rizzdb_core::query_memory::batch_bytes(&b);
        let rows = b.len();
        if rows > 0 {
            // A dictionary-encoded run batch omits `VALUE_OVERHEAD` per row, while a later
            // memtable batch of the same table uses plain `Text`; include that expansion in the
            // headroom estimate so blocking operators spill before switching sources.
            let dict_cols = b
                .columns
                .iter()
                .filter(|c| matches!(c.data(), rizzdb_core::ColumnVec::Dict(_)))
                .count();
            let worst = bytes.saturating_add(
                rows.saturating_mul(dict_cols)
                    .saturating_mul(rizzdb_core::query_memory::VALUE_OVERHEAD + 32),
            );
            let full = worst.saturating_mul(1024).div_ceil(rows).max(worst);
            rc.observe_scan_batch(full);
        }
        Reservation::new(rc).grow(bytes)?;
        Ok(b)
    }))
}

/// Iterator over materialized `SELECT ... FOR UPDATE/SHARE` or late-materialized Top-N batches
/// that keeps its `QueryMemoryPool` reservation alive until the batches are consumed.
pub(super) struct HeldLockingBatches<'a> {
    pub(super) rows: std::vec::IntoIter<ResultBatch>,
    pub(super) _held: Reservation<'a>,
}

impl Iterator for HeldLockingBatches<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(Ok)
    }
}

/// Bounded max-heap entry for two-phase Top-N late materialization: compares by `(keys, seq)`
/// using [`cmp_order`], so `BinaryHeap::peek` holds the worst row currently in the top `k`.
pub(super) struct LateTopEntry {
    pub(super) keys: Vec<Value>,
    pub(super) seq: u64,
    pub(super) row_id: RowId,
    pub(super) orders: Arc<[Order]>,
    pub(super) bytes: usize,
}

impl PartialEq for LateTopEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for LateTopEntry {}

impl PartialOrd for LateTopEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LateTopEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((a, b), &ord) in self.keys.iter().zip(&other.keys).zip(self.orders.iter()) {
            let c = cmp_order(a, b, ord);
            if c != Ordering::Equal {
                return c;
            }
        }
        self.seq.cmp(&other.seq)
    }
}

/// Reorders a `RowId`-sorted `Batch` into the exact sequence of `order`.
pub(super) fn in_order_batch(batch: Batch, order: &[RowId]) -> Batch {
    let at: rizzdb_core::FxMap<RowId, usize> = batch
        .row_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i))
        .collect();
    let rows: Vec<usize> = order.iter().filter_map(|id| at.get(id).copied()).collect();
    Batch {
        row_ids: rows.iter().map(|&r| batch.row_ids[r]).collect(),
        columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
    }
}

/// Remaps depth-0 input column slots in `e` according to `slot_map` (for Phase-1 projection).
pub(super) fn remap_slot_map(e: &mut TypedExpr, slot_map: &rizzdb_core::FxMap<usize, usize>) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
        && let Some(&mapped) = slot_map.get(&b.slot.0)
    {
        b.slot = SlotId(mapped);
    }
    e.for_each_child_mut(|c| remap_slot_map(c, slot_map));
}

/// Phase-2 streaming iterator for two-phase Top-N late materialization: fetches full columns,
/// JSON projections, and FTS columns using the shared [`crate::spill::AdaptiveChunker`] with
/// speculative chunk-halving retry down to 1 row so wide-row high-`LIMIT` queries stay within
/// tight query memory budgets (`ADR-0080`).
pub(super) struct LateMaterializeIter<'a> {
    plan: &'a SelectPlan,
    table: &'a TableSource,
    compiled: Arc<Compiled>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    order: Vec<RowId>,
    pos: usize,
    chunker: crate::spill::AdaptiveChunker,
    first_batch: Option<ResultBatch>,
    cur_batch_held: Reservation<'a>,
    _order_held: Reservation<'a>,
    done: bool,
}

impl<'a> LateMaterializeIter<'a> {
    pub(super) fn new(
        plan: &'a SelectPlan,
        table: &'a TableSource,
        compiled: Arc<Compiled>,
        env: Env<'a>,
        storage: &'a dyn Storage,
        order: Vec<RowId>,
        order_held: Reservation<'a>,
    ) -> Self {
        let rc = env.rc;
        let chunker =
            crate::spill::AdaptiveChunker::new(16, 256, crate::spill::OUT_BATCH_BYTES, rc);
        Self {
            plan,
            table,
            compiled,
            env,
            storage,
            order,
            pos: 0,
            chunker,
            first_batch: None,
            cur_batch_held: Reservation::new(rc),
            _order_held: order_held,
            done: false,
        }
    }

    /// Materializes the first output batch while the caller's `SpeculativeGuard` is active so
    /// wide rows that cannot fit even at 1 row fall back cleanly to spilling `RunSorter`.
    pub(super) fn prime_first_batch(&mut self) -> Result<()> {
        if let Some(batch) = self.next_inner()? {
            self.first_batch = Some(batch);
        }
        Ok(())
    }

    fn next_inner(&mut self) -> Result<Option<ResultBatch>> {
        self.cur_batch_held.clear();
        let metered = self.env.rc.metered();
        while !self.done && self.pos < self.order.len() {
            self.env.rc.check_cancel()?;
            let avail = self.order.len() - self.pos;
            let take = self.chunker.chunk_size().min(avail);
            let chunk_order = &self.order[self.pos..self.pos + take];
            let can_retry = take > 1 && metered;
            let res: Result<Option<(ResultBatch, usize)>> = (|| {
                let _spec = can_retry.then(|| rizzdb_core::ctx::SpeculativeGuard::new(self.env.rc));
                let mut sorted_ids = chunk_order.to_vec();
                sorted_ids.sort_unstable();
                let t = self.table;
                let fetched = if t.scan.projs.is_empty() {
                    self.storage.rows_by_id(t.table, &sorted_ids, &t.columns)?
                } else {
                    self.storage.rows_by_id_with_json(
                        t.table,
                        &sorted_ids,
                        &t.columns,
                        &t.scan.projs,
                    )?
                };
                let mut batch = in_order_batch(fetched, chunk_order);
                if let Some(f) = &t.fts {
                    batch =
                        fts::decorate_batch(f, t.table, &t.def, batch, &self.env, self.storage)?;
                }
                if batch.row_ids.is_empty() {
                    return Ok(None);
                }
                let fetched_bytes = columns_bytes(&batch.columns, batch.row_ids.len());
                let input_rb = if batch.columns.is_empty() {
                    nulls(batch.row_ids.len())
                } else {
                    ResultBatch::new(batch.columns)
                };
                let proj = project(&self.compiled, input_rb, &self.env)?;
                let mut cols = proj.into_columns();
                cols.truncate(self.plan.visible);
                let mut out_cols = Vec::with_capacity(self.plan.visible.min(cols.len()));
                for (c, &dt) in cols.into_iter().zip(&self.plan.types[..self.plan.visible]) {
                    out_cols.push(declared(c, dt)?);
                }
                let out_rb = ResultBatch::new(out_cols);
                let out_bytes = columns_bytes(out_rb.columns(), out_rb.len());
                if metered {
                    self.cur_batch_held.grow(out_bytes)?;
                }
                Ok(Some((out_rb, out_bytes.max(fetched_bytes))))
            })();
            match res {
                Ok(Some((rb, observed_bytes))) => {
                    self.pos += take;
                    self.chunker
                        .observe_batch(rb.len(), observed_bytes, self.env.rc);
                    return Ok(Some(rb));
                }
                Ok(None) => {
                    self.pos += take;
                    self.chunker.observe_empty(self.env.rc);
                }
                Err(Error::MemoryBudgetExceeded { .. }) if can_retry => {
                    self.cur_batch_held.clear();
                    self.chunker.halve_on_oom(take);
                }
                Err(e) => {
                    self.cur_batch_held.clear();
                    self.done = true;
                    return Err(e);
                }
            }
        }
        Ok(None)
    }
}

impl Iterator for LateMaterializeIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(batch) = self.first_batch.take() {
            return Some(Ok(batch));
        }
        self.next_inner().transpose()
    }
}
