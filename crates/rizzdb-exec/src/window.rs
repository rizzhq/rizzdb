//! SQL window function execution (`OVER ([PARTITION BY ...] [ORDER BY ...] [ROWS|RANGE|GROUPS ...])`,
//! `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`,
//! `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, and windowed `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` with
//! optional `FILTER (WHERE ...)`).

use std::cmp::Ordering;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, SqlSetKey, TableId, Value};
use rizzdb_sql::{
    BoundOrderTarget, BoundProjection, BoundSelect, BoundWindowOrder, BoundWindowSpec,
    ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr, WindowFrame, WindowFrameBound,
    WindowFrameUnits, WindowFunc, contains_window,
};

use crate::agg::AggState;
use crate::aggregate;
use crate::expr::{self, Env};
use crate::select::{self, SelectPlan, Source, covered, walk};
use crate::storage::Storage;

/// One deduplicated window function call planned on top of a base row stream.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowCall {
    pub(crate) func: WindowFunc,
    pub(crate) args: Vec<TypedExpr>,
    pub(crate) filter: Option<TypedExpr>,
    pub(crate) over: BoundWindowSpec,
    pub(crate) out_type: DataType,
}

/// Physical window operator materializing its input stream, partitioning and sorting per distinct
/// `(PARTITION BY, ORDER BY)` spec, and appending each window call's output column.
#[derive(Clone, Debug)]
pub(crate) struct Window {
    input: SelectPlan,
    base_types: Vec<DataType>,
    calls: Vec<WindowCall>,
    output_types: Vec<DataType>,
}

/// Whether `s` contains any window function in its select list or `ORDER BY`.
pub(crate) fn has_windows(s: &BoundSelect) -> bool {
    s.projections.iter().any(|p| contains_window(&p.expr))
        || s.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => contains_window(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}

/// Plans a `SELECT` containing one or more window functions (optionally on top of aggregation).
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let (base_plan, base_types, mut outputs) = if aggregate::aggregates(s) {
        let (agg, outputs, having) = aggregate::plan(s)?;
        let base_types = agg.types().to_vec();
        let base_cols: Vec<(String, DataType)> = base_types
            .iter()
            .enumerate()
            .map(|(i, t)| (format!("#b{i}"), *t))
            .collect();
        let identity: Vec<TypedExpr> = base_types
            .iter()
            .enumerate()
            .map(|(i, t)| {
                TypedExpr::Column(ColumnBinding {
                    scope: s.input_scope.scope_id,
                    slot: SlotId(i),
                    depth: 0,
                    data_type: *t,
                })
            })
            .collect();
        let mut shape = s.clone();
        shape.distinct = false;
        shape.order_by.clear();
        (
            shape.limit,
            shape.offset,
            shape.limit_expr,
            shape.offset_expr,
        ) = (None, None, None, None);
        if let Some(h) = &having
            && !covered(h)
        {
            return None;
        }
        let base_plan = select::finish(
            Source::Aggregate(Box::new(agg)),
            &shape,
            &base_cols,
            having,
            identity,
            Vec::new(),
            None,
        )?;
        (base_plan, base_types, outputs)
    } else {
        let mut inner = s.clone();
        inner.order_by.clear();
        inner.distinct = false;
        inner.wildcard = false;
        (
            inner.limit,
            inner.offset,
            inner.limit_expr,
            inner.offset_expr,
        ) = (None, None, None, None);
        let base_types: Vec<DataType> = if inner.input_scope.entries.is_empty() {
            inner.projections = vec![BoundProjection {
                name: "#dummy".to_owned(),
                expr: TypedExpr::Literal(Value::Int64(0), ExprType::Known(DataType::Int64)),
                data_type: DataType::Int64,
            }];
            vec![DataType::Int64]
        } else {
            inner.projections = inner
                .input_scope
                .entries
                .iter()
                .map(|e| BoundProjection {
                    name: e.name.clone(),
                    expr: TypedExpr::Column(e.binding),
                    data_type: e.binding.data_type,
                })
                .collect();
            inner
                .input_scope
                .entries
                .iter()
                .map(|e| e.binding.data_type)
                .collect()
        };
        let base_cols: Vec<(String, DataType)> = inner
            .projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        let base_plan = select::plan_rows(&inner, &base_cols)?;
        let mut outputs: Vec<TypedExpr> = s.projections.iter().map(|p| p.expr.clone()).collect();
        for o in &s.order_by {
            if let BoundOrderTarget::Expr(e) = &o.target {
                outputs.push(e.clone());
            }
        }
        (base_plan, base_types, outputs)
    };

    let base_width = base_types.len();
    let scope_id = s.input_scope.scope_id;
    let mut calls: Vec<WindowCall> = Vec::new();
    for out in &mut outputs {
        extract_windows(out, base_width, scope_id, &mut calls);
    }
    if calls.is_empty() {
        return None;
    }

    // Verify all expressions are covered by the scalar evaluator.
    for e in outputs
        .iter()
        .chain(s.limit_expr.iter())
        .chain(s.offset_expr.iter())
    {
        if !covered(e) {
            return None;
        }
    }
    for call in &calls {
        for e in call
            .args
            .iter()
            .chain(call.filter.iter())
            .chain(call.over.partition_by.iter())
            .chain(call.over.order_by.iter().map(|o| &o.expr))
        {
            if !covered(e) {
                return None;
            }
        }
        if let Some(frame) = &call.over.frame {
            for b in [&frame.start, &frame.end] {
                match b {
                    WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e)
                        if !covered(e) =>
                    {
                        return None;
                    }
                    _ => {}
                }
            }
        }
    }

    let mut output_types = base_types.clone();
    output_types.extend(calls.iter().map(|c| c.out_type));

    let visible = columns.len();
    let mut sort = Vec::new();
    let mut extra = visible;
    for o in &s.order_by {
        match &o.target {
            BoundOrderTarget::OutputSlot(slot) => sort.push((slot.0, o.order)),
            BoundOrderTarget::Expr(_) => {
                sort.push((extra, o.order));
                extra += 1;
            }
        }
    }

    select::finish(
        Source::Window(Box::new(Window {
            input: base_plan,
            base_types,
            calls,
            output_types,
        })),
        s,
        columns,
        None,
        outputs,
        sort,
        None,
    )
}

fn extract_windows(
    expr: &mut TypedExpr,
    base_width: usize,
    scope: ScopeId,
    calls: &mut Vec<WindowCall>,
) {
    if let TypedExpr::Window {
        func,
        args,
        filter,
        over,
        ty,
    } = expr
    {
        let out_type = ty.as_data_type().unwrap_or(DataType::Int64);
        let call = WindowCall {
            func: *func,
            args: args.clone(),
            filter: filter.as_deref().cloned(),
            over: (**over).clone(),
            out_type,
        };
        let idx = match calls.iter().position(|c| *c == call) {
            Some(p) => p,
            None => {
                calls.push(call);
                calls.len() - 1
            }
        };
        *expr = TypedExpr::Column(ColumnBinding {
            scope,
            slot: SlotId(base_width + idx),
            depth: 0,
            data_type: out_type,
        });
        return;
    }
    expr.for_each_child_mut(|c| extract_windows(c, base_width, scope, calls));
}

impl Window {
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let names: Vec<String> = self
            .calls
            .iter()
            .map(|c| c.func.display_name().to_uppercase())
            .collect();
        out.push(format!("WindowAgg funcs=[{}]", names.join(", ")));
        self.input.explain_input(env, storage, None, out)
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.input.tables()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        if self.input.calls(names) {
            return true;
        }
        self.calls.iter().any(|c| {
            let mut hit = false;
            for e in c
                .args
                .iter()
                .chain(c.filter.iter())
                .chain(c.over.partition_by.iter())
                .chain(c.over.order_by.iter().map(|o| &o.expr))
            {
                walk(e, |n| {
                    if let TypedExpr::Func { name, .. } = n
                        && names.contains(&name.as_str())
                    {
                        hit = true;
                    }
                });
            }
            hit
        })
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.input.number_scans(next);
    }

    /// Executes the window operator over its materialized input, metered through `MemoryManager`
    /// with cooperative cancellation checks.
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = Reservation::new(env.rc);
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let width = self.base_types.len();

        for batch in self.input.run(env, storage)? {
            env.rc.check_cancel()?;
            let batch = batch?;
            let n = batch.len();
            if n == 0 {
                continue;
            }
            let batch_bytes = columns_bytes(batch.columns(), n).saturating_add(n * 32);
            held.grow(batch_bytes)?;
            rows.reserve(n);
            let cols = batch.columns();
            for r in 0..n {
                let mut row = Vec::with_capacity(width);
                for c in cols {
                    row.push(c.get(r));
                }
                rows.push(row);
            }
        }

        let n = rows.len();
        if n == 0 {
            return Ok(Box::new(std::iter::empty()));
        }

        // Group window calls sharing identical `(partition_by, order_by)` so each distinct
        // sort order is computed once.
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (idx, call) in self.calls.iter().enumerate() {
            if let Some(g) = groups.iter_mut().find(|g| {
                let rep = &self.calls[g[0]];
                rep.over.partition_by == call.over.partition_by
                    && rep.over.order_by == call.over.order_by
            }) {
                g.push(idx);
            } else {
                groups.push(vec![idx]);
            }
        }

        let mut win_outputs: Vec<Vec<Value>> = vec![Vec::new(); self.calls.len()];
        let mut last_perm: Vec<usize> = (0..n).collect();

        for group in groups {
            env.rc.check_cancel()?;
            let rep = &self.calls[group[0]];
            let p_len = rep.over.partition_by.len();
            let o_len = rep.over.order_by.len();

            // Pre-evaluate partition & order keys for all rows once.
            let mut p_keys: Vec<Vec<Value>> = Vec::with_capacity(n);
            let mut o_keys: Vec<Vec<Value>> = Vec::with_capacity(n);
            let mut key_bytes = 0usize;
            for (r_idx, row) in rows.iter().enumerate() {
                if r_idx % 256 == 0 {
                    env.rc.check_cancel()?;
                }
                let mut pk = Vec::with_capacity(p_len);
                for pe in &rep.over.partition_by {
                    let v = expr::eval_row(pe, row, &[], &env)?;
                    key_bytes = key_bytes.saturating_add(value_bytes(&v));
                    pk.push(v);
                }
                p_keys.push(pk);

                let mut ok = Vec::with_capacity(o_len);
                for oe in &rep.over.order_by {
                    let v = expr::eval_row(&oe.expr, row, &[], &env)?;
                    key_bytes = key_bytes.saturating_add(value_bytes(&v));
                    ok.push(v);
                }
                o_keys.push(ok);
            }
            let mut group_mem = Reservation::new(env.rc);
            group_mem.grow(key_bytes.saturating_add(n * std::mem::size_of::<usize>()))?;

            // Stable sort row indices by (partition_by ASC NULLS FIRST, order_by per spec).
            let mut perm: Vec<usize> = (0..n).collect();
            let o_specs: &[BoundWindowOrder] = &rep.over.order_by;
            perm.sort_by(|&a, &b| {
                for (pa, pb) in p_keys[a].iter().zip(&p_keys[b]).take(p_len) {
                    let c = cmp_order(pa, pb, Order::new(false, true));
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                for (k, os) in o_specs.iter().enumerate() {
                    let c = cmp_order(&o_keys[a][k], &o_keys[b][k], os.order);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });

            // Identify contiguous partition ranges in `perm`.
            let mut partitions: Vec<(usize, usize)> = Vec::new();
            let mut p_start = 0usize;
            while p_start < n {
                let mut p_end = p_start + 1;
                if p_len == 0 {
                    p_end = n;
                } else {
                    while p_end < n && keys_equal(&p_keys[perm[p_start]], &p_keys[perm[p_end]]) {
                        p_end += 1;
                    }
                }
                partitions.push((p_start, p_end));
                p_start = p_end;
            }

            // Evaluate each window call in this `(partition_by, order_by)` group.
            for call_idx in group {
                let call = &self.calls[call_idx];
                let mut out = vec![Value::Null; n];
                let mut out_bytes = n * std::mem::size_of::<Value>();
                held.grow(out_bytes)?;
                out_bytes = 0;

                for &(ps, pe) in &partitions {
                    env.rc.check_cancel()?;
                    let part = &perm[ps..pe];
                    eval_partition(call, part, &rows, &o_keys, &env, &mut out, &mut out_bytes)?;
                }
                if out_bytes > 0 {
                    held.grow(out_bytes)?;
                }
                win_outputs[call_idx] = out;
            }
            last_perm = perm;
        }

        // Emit rows in the last window's sort order (matching PostgreSQL WindowAgg output order
        // when no outer ORDER BY is present).
        Ok(Box::new(WindowIter {
            rows,
            win_outputs,
            order: last_perm,
            pos: 0,
            types: &self.output_types,
            _held: held,
        }))
    }
}

struct WindowIter<'a> {
    rows: Vec<Vec<Value>>,
    win_outputs: Vec<Vec<Value>>,
    order: Vec<usize>,
    pos: usize,
    types: &'a [DataType],
    _held: Reservation<'a>,
}

impl Iterator for WindowIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.order.len() {
            return None;
        }
        let end = (self.pos + crate::select::OUT_BATCH_ROWS).min(self.order.len());
        let count = end - self.pos;
        let mut cols: Vec<Column> = self
            .types
            .iter()
            .map(|t| Column::with_capacity(*t, count))
            .collect();
        let base_len = self.rows[0].len();
        for &r_idx in &self.order[self.pos..end] {
            for (c_idx, v) in self.rows[r_idx].iter().enumerate() {
                if let Err(message) = cols[c_idx].try_push(v) {
                    return Some(Err(Error::InvalidQuery { message }));
                }
            }
            for (w_idx, wcol) in self.win_outputs.iter().enumerate() {
                if let Err(message) = cols[base_len + w_idx].try_push(&wcol[r_idx]) {
                    return Some(Err(Error::InvalidQuery { message }));
                }
            }
        }
        self.pos = end;
        Some(Ok(ResultBatch::new(cols)))
    }
}

fn keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| SqlSetKey(x.clone()) == SqlSetKey(y.clone()))
}

fn cmp_order(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let is_nan = |v: &Value| {
                matches!(v, Value::Float32(f) if f.get().is_nan())
                    || matches!(v, Value::Float64(f) if f.get().is_nan())
            };
            let ord =
                a.sql_cmp_mixed(b)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| match (is_nan(a), is_nan(b)) {
                        (true, true) => Ordering::Equal,
                        (true, false) => Ordering::Greater,
                        (false, true) => Ordering::Less,
                        (false, false) => Ordering::Equal,
                    });
            if order.is_desc() { ord.reverse() } else { ord }
        }
    }
}

/// Evaluates `call` over one contiguous sorted partition `part` (indices into `rows`).
fn eval_partition(
    call: &WindowCall,
    part: &[usize],
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    env: &Env<'_>,
    out: &mut [Value],
    out_bytes: &mut usize,
) -> Result<()> {
    let m = part.len();
    let has_order = !call.over.order_by.is_empty();

    // Precompute peer group boundaries within `part`:
    // `peer_groups[g] = (start, end_exclusive)`, `row_peer[i] = g`.
    let mut peer_groups: Vec<(usize, usize)> = Vec::new();
    let mut row_peer: Vec<usize> = vec![0; m];
    if !has_order {
        peer_groups.push((0, m));
    } else {
        let mut g_start = 0usize;
        while g_start < m {
            let mut g_end = g_start + 1;
            while g_end < m && keys_equal(&o_keys[part[g_start]], &o_keys[part[g_end]]) {
                g_end += 1;
            }
            let gid = peer_groups.len();
            for slot in &mut row_peer[g_start..g_end] {
                *slot = gid;
            }
            peer_groups.push((g_start, g_end));
            g_start = g_end;
        }
    }

    let mut write_out = |row_idx: usize, v: Value| {
        *out_bytes = out_bytes.saturating_add(value_bytes(&v));
        out[row_idx] = v;
    };

    match call.func {
        WindowFunc::RowNumber => {
            for (i, &r_idx) in part.iter().enumerate() {
                write_out(r_idx, Value::Int64((i + 1) as i64));
            }
            return Ok(());
        }
        WindowFunc::Rank => {
            for (i, &r_idx) in part.iter().enumerate() {
                let (ps, _) = peer_groups[row_peer[i]];
                write_out(r_idx, Value::Int64((ps + 1) as i64));
            }
            return Ok(());
        }
        WindowFunc::DenseRank => {
            for (i, &r_idx) in part.iter().enumerate() {
                write_out(r_idx, Value::Int64((row_peer[i] + 1) as i64));
            }
            return Ok(());
        }
        WindowFunc::PercentRank => {
            let denom = (m.saturating_sub(1)) as f64;
            for (i, &r_idx) in part.iter().enumerate() {
                let v = if m <= 1 {
                    0.0
                } else {
                    let (ps, _) = peer_groups[row_peer[i]];
                    (ps as f64) / denom
                };
                write_out(r_idx, Value::float(v));
            }
            return Ok(());
        }
        WindowFunc::CumeDist => {
            let mf = m as f64;
            for (i, &r_idx) in part.iter().enumerate() {
                let (_, pe) = peer_groups[row_peer[i]];
                let ratio = (pe as f64) / mf;
                write_out(r_idx, Value::float(ratio));
            }
            return Ok(());
        }
        WindowFunc::Ntile => {
            for (i, &r_idx) in part.iter().enumerate() {
                let nv = expr::eval_row(&call.args[0], &rows[r_idx], &[], env)?;
                let v = if nv == Value::Null {
                    Value::Null
                } else {
                    let n_buckets = nv.as_i64().ok_or_else(|| Error::InvalidQuery {
                        message: "NTILE argument must be an integer".to_owned(),
                    })?;
                    if n_buckets <= 0 {
                        return Err(Error::InvalidQuery {
                            message: "argument of ntile must be greater than zero".to_owned(),
                        });
                    }
                    let nb = n_buckets as usize;
                    let base = m / nb;
                    let rem = m % nb;
                    let bucket = if i < rem * (base + 1) {
                        i / (base + 1) + 1
                    } else {
                        rem + (i - rem * (base + 1)) / base.max(1) + 1
                    };
                    Value::Int64(bucket as i64)
                };
                write_out(r_idx, v);
            }
            return Ok(());
        }
        WindowFunc::Lag | WindowFunc::Lead => {
            let is_lead = call.func == WindowFunc::Lead;
            // Pre-evaluate arg0 across partition so LAG/LEAD lookups are O(1).
            let mut vals = Vec::with_capacity(m);
            for &r_idx in part {
                vals.push(expr::eval_row(&call.args[0], &rows[r_idx], &[], env)?);
            }
            for (i, &r_idx) in part.iter().enumerate() {
                let offset_opt = if let Some(off_e) = call.args.get(1) {
                    let ov = expr::eval_row(off_e, &rows[r_idx], &[], env)?;
                    if ov == Value::Null {
                        None
                    } else {
                        Some(ov.as_i64().ok_or_else(|| Error::InvalidQuery {
                            message: "LAG/LEAD offset must be an integer".to_owned(),
                        })?)
                    }
                } else {
                    Some(1i64)
                };
                let val = match offset_opt {
                    None => Value::Null,
                    Some(off) => {
                        let target = if is_lead {
                            (i as i128) + i128::from(off)
                        } else {
                            (i as i128) - i128::from(off)
                        };
                        if target >= 0 && (target as usize) < m {
                            vals[target as usize].clone()
                        } else if let Some(def_e) = call.args.get(2) {
                            expr::eval_row(def_e, &rows[r_idx], &[], env)?
                        } else {
                            Value::Null
                        }
                    }
                };
                write_out(r_idx, val);
            }
            return Ok(());
        }
        _ => {}
    }

    // Frame-based functions: FIRST_VALUE, LAST_VALUE, NTH_VALUE, and windowed aggregates.
    let default_frame = if has_order {
        WindowFrame {
            units: WindowFrameUnits::Range,
            start: WindowFrameBound::UnboundedPreceding,
            end: WindowFrameBound::CurrentRow,
        }
    } else {
        WindowFrame {
            units: WindowFrameUnits::Range,
            start: WindowFrameBound::UnboundedPreceding,
            end: WindowFrameBound::UnboundedFollowing,
        }
    };
    let frame = call.over.frame.as_ref().unwrap_or(&default_frame);

    match call.func {
        WindowFunc::FirstValue | WindowFunc::LastValue | WindowFunc::NthValue => {
            let mut vals = Vec::with_capacity(m);
            for &r_idx in part {
                vals.push(expr::eval_row(&call.args[0], &rows[r_idx], &[], env)?);
            }
            for (i, &r_idx) in part.iter().enumerate() {
                if i % 256 == 0 {
                    env.rc.check_cancel()?;
                }
                let Some((fs, fe)) = frame_bounds(
                    frame,
                    i,
                    part,
                    rows,
                    o_keys,
                    &call.over.order_by,
                    &peer_groups,
                    &row_peer,
                    env,
                )?
                else {
                    write_out(r_idx, Value::Null);
                    continue;
                };
                let v = match call.func {
                    WindowFunc::FirstValue => vals[fs].clone(),
                    WindowFunc::LastValue => vals[fe].clone(),
                    WindowFunc::NthValue => {
                        let nv = expr::eval_row(&call.args[1], &rows[r_idx], &[], env)?;
                        if nv == Value::Null {
                            Value::Null
                        } else {
                            let nth = nv.as_i64().ok_or_else(|| Error::InvalidQuery {
                                message: "NTH_VALUE argument must be an integer".to_owned(),
                            })?;
                            if nth <= 0 {
                                return Err(Error::InvalidQuery {
                                    message: "argument of nth_value must be greater than zero"
                                        .to_owned(),
                                });
                            }
                            let idx = fs.saturating_add((nth as usize) - 1);
                            if idx <= fe {
                                vals[idx].clone()
                            } else {
                                Value::Null
                            }
                        }
                    }
                    _ => unreachable!(),
                };
                write_out(r_idx, v);
            }
            Ok(())
        }
        WindowFunc::Agg(agg_func) => {
            let input_ty = call.args.first().and_then(TypedExpr::data_type);
            let mut arg_vals: Vec<Option<Value>> = Vec::with_capacity(m);
            for (i, &r_idx) in part.iter().enumerate() {
                if i % 256 == 0 {
                    env.rc.check_cancel()?;
                }
                let passed = match &call.filter {
                    Some(flt) => expr::eval_row(flt, &rows[r_idx], &[], env)? == Value::Bool(true),
                    None => true,
                };
                if !passed {
                    arg_vals.push(None);
                } else if let Some(ae) = call.args.first() {
                    arg_vals.push(Some(expr::eval_row(ae, &rows[r_idx], &[], env)?));
                } else {
                    arg_vals.push(Some(Value::Int64(1))); // COUNT(*) marker
                }
            }
            let is_star = call.args.is_empty();

            let mut agg_mem = Reservation::new(env.rc);
            // Fast O(m) path: whole-partition frame (UNBOUNDED PRECEDING .. UNBOUNDED FOLLOWING).
            if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
                && matches!(frame.end, WindowFrameBound::UnboundedFollowing)
            {
                let mut state = AggState::new(agg_func).with_input(input_ty);
                for v in arg_vals.iter().flatten() {
                    if is_star {
                        state.push_star();
                    } else {
                        state.push(v.clone(), &mut agg_mem)?;
                    }
                }
                let res = state.finish()?;
                for &r_idx in part {
                    write_out(r_idx, res.clone());
                }
                return Ok(());
            }

            // Fast O(m) running-prefix path: UNBOUNDED PRECEDING .. CURRENT ROW (ROWS / RANGE / GROUPS).
            if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
                && matches!(frame.end, WindowFrameBound::CurrentRow)
            {
                let mut state = AggState::new(agg_func).with_input(input_ty);
                if frame.units == WindowFrameUnits::Rows {
                    for (i, &r_idx) in part.iter().enumerate() {
                        if let Some(v) = &arg_vals[i] {
                            if is_star {
                                state.push_star();
                            } else {
                                state.push(v.clone(), &mut agg_mem)?;
                            }
                        }
                        let snap = state.clone().finish()?;
                        write_out(r_idx, snap);
                    }
                } else {
                    // RANGE or GROUPS: advance one whole peer group at a time.
                    for &(gs, ge) in &peer_groups {
                        for v in arg_vals[gs..ge].iter().flatten() {
                            if is_star {
                                state.push_star();
                            } else {
                                state.push(v.clone(), &mut agg_mem)?;
                            }
                        }
                        let snap = state.clone().finish()?;
                        for &r_idx in &part[gs..ge] {
                            write_out(r_idx, snap.clone());
                        }
                    }
                }
                return Ok(());
            }

            // General frame path: compute [fs..=fe] per row.
            for (i, &r_idx) in part.iter().enumerate() {
                if i % 256 == 0 {
                    env.rc.check_cancel()?;
                }
                let mut state = AggState::new(agg_func).with_input(input_ty);
                let mut row_mem = Reservation::new(env.rc);
                if let Some((fs, fe)) = frame_bounds(
                    frame,
                    i,
                    part,
                    rows,
                    o_keys,
                    &call.over.order_by,
                    &peer_groups,
                    &row_peer,
                    env,
                )? {
                    for v in arg_vals[fs..=fe].iter().flatten() {
                        if is_star {
                            state.push_star();
                        } else {
                            state.push(v.clone(), &mut row_mem)?;
                        }
                    }
                }
                let v = state.finish()?;
                write_out(r_idx, v);
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

/// Computes the inclusive `[start, end]` frame indices within `part` for row `i`, or `None` if
/// the frame is empty.
#[allow(clippy::too_many_arguments)]
fn frame_bounds(
    frame: &WindowFrame,
    i: usize,
    part: &[usize],
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    order_by: &[BoundWindowOrder],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    env: &Env<'_>,
) -> Result<Option<(usize, usize)>> {
    let m = part.len();
    if m == 0 {
        return Ok(None);
    }
    let cur_row = &rows[part[i]];
    let (fs, fe): (isize, isize) = match frame.units {
        WindowFrameUnits::Rows => {
            let start = match &frame.start {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => i as isize,
                WindowFrameBound::Preceding(e) => {
                    let off = eval_nonneg_int_offset(e, cur_row, env)?;
                    (i as isize).saturating_sub(off)
                }
                WindowFrameBound::Following(e) => {
                    let off = eval_nonneg_int_offset(e, cur_row, env)?;
                    (i as isize).saturating_add(off)
                }
                WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
            };
            let end = match &frame.end {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => i as isize,
                WindowFrameBound::Preceding(e) => {
                    let off = eval_nonneg_int_offset(e, cur_row, env)?;
                    (i as isize).saturating_sub(off)
                }
                WindowFrameBound::Following(e) => {
                    let off = eval_nonneg_int_offset(e, cur_row, env)?;
                    (i as isize).saturating_add(off)
                }
                WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
            };
            (start, end)
        }
        WindowFrameUnits::Groups => {
            let cur_g = row_peer[i] as isize;
            let ng = peer_groups.len() as isize;
            let start_g = match &frame.start {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => cur_g,
                WindowFrameBound::Preceding(e) => {
                    cur_g.saturating_sub(eval_nonneg_int_offset(e, cur_row, env)?)
                }
                WindowFrameBound::Following(e) => {
                    cur_g.saturating_add(eval_nonneg_int_offset(e, cur_row, env)?)
                }
                WindowFrameBound::UnboundedFollowing => ng - 1,
            };
            let end_g = match &frame.end {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => cur_g,
                WindowFrameBound::Preceding(e) => {
                    cur_g.saturating_sub(eval_nonneg_int_offset(e, cur_row, env)?)
                }
                WindowFrameBound::Following(e) => {
                    cur_g.saturating_add(eval_nonneg_int_offset(e, cur_row, env)?)
                }
                WindowFrameBound::UnboundedFollowing => ng - 1,
            };
            if start_g >= ng || end_g < 0 || start_g > end_g {
                return Ok(None);
            }
            let s_idx = peer_groups[start_g.max(0) as usize].0 as isize;
            let e_idx = (peer_groups[end_g.min(ng - 1) as usize].1 as isize) - 1;
            (s_idx, e_idx)
        }
        WindowFrameUnits::Range => {
            let (ps, pe) = peer_groups[row_peer[i]];
            let is_desc = order_by.first().is_some_and(|o| o.order.is_desc());
            let start = match &frame.start {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => ps as isize,
                WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
                WindowFrameBound::Preceding(e) => {
                    let off = expr::eval_row(e, cur_row, &[], env)?;
                    validate_nonneg_range_offset(&off)?;
                    range_lower_bound(part, o_keys, i, ps, pe, &off, true, is_desc)?
                }
                WindowFrameBound::Following(e) => {
                    let off = expr::eval_row(e, cur_row, &[], env)?;
                    validate_nonneg_range_offset(&off)?;
                    range_lower_bound(part, o_keys, i, ps, pe, &off, false, is_desc)?
                }
            };
            let end = match &frame.end {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::CurrentRow => (pe as isize) - 1,
                WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
                WindowFrameBound::Preceding(e) => {
                    let off = expr::eval_row(e, cur_row, &[], env)?;
                    validate_nonneg_range_offset(&off)?;
                    range_upper_bound(part, o_keys, i, ps, pe, &off, true, is_desc)?
                }
                WindowFrameBound::Following(e) => {
                    let off = expr::eval_row(e, cur_row, &[], env)?;
                    validate_nonneg_range_offset(&off)?;
                    range_upper_bound(part, o_keys, i, ps, pe, &off, false, is_desc)?
                }
            };
            (start, end)
        }
    };

    let lo = fs.max(0);
    let hi = fe.min((m as isize) - 1);
    if lo > hi {
        Ok(None)
    } else {
        Ok(Some((lo as usize, hi as usize)))
    }
}

fn eval_nonneg_int_offset(e: &TypedExpr, row: &[Value], env: &Env<'_>) -> Result<isize> {
    let v = expr::eval_row(e, row, &[], env)?;
    if v == Value::Null {
        return Err(Error::InvalidQuery {
            message: "frame offset must not be null".to_owned(),
        });
    }
    let n = v.as_i64().ok_or_else(|| Error::InvalidQuery {
        message: "ROWS/GROUPS frame offset must be an integer".to_owned(),
    })?;
    if n < 0 {
        return Err(Error::InvalidQuery {
            message: "frame offset must not be negative".to_owned(),
        });
    }
    Ok(isize::try_from(n).unwrap_or(isize::MAX / 2))
}

fn validate_nonneg_range_offset(v: &Value) -> Result<()> {
    if *v == Value::Null {
        return Err(Error::InvalidQuery {
            message: "frame offset must not be null".to_owned(),
        });
    }
    if v.is_negative_or_nan_numeric() {
        return Err(Error::InvalidQuery {
            message: "frame offset must not be negative or NaN".to_owned(),
        });
    }
    if let Value::Text(s) = v {
        let us = parse_pg_interval_micros(s)?;
        if us < 0 {
            return Err(Error::InvalidQuery {
                message: "frame offset must not be negative".to_owned(),
            });
        }
    }
    Ok(())
}

/// First index `j` in `part` that satisfies the `RANGE` lower bound (`preceding` vs `following`)
/// relative to `o_keys[part[i]][0]`.
#[allow(clippy::too_many_arguments)]
fn range_lower_bound(
    part: &[usize],
    o_keys: &[Vec<Value>],
    i: usize,
    ps: usize,
    _pe: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<isize> {
    let cur = &o_keys[part[i]][0];
    if *cur == Value::Null {
        return Ok(ps as isize);
    }
    let m = part.len();
    for (j, &rj) in part.iter().enumerate() {
        let cand = &o_keys[rj][0];
        if *cand == Value::Null {
            continue;
        }
        if range_in_lower(cand, cur, off, preceding, is_desc)? {
            return Ok(j as isize);
        }
    }
    Ok(m as isize)
}

/// Last index `j` in `part` that satisfies the `RANGE` upper bound (`preceding` vs `following`)
/// relative to `o_keys[part[i]][0]`.
#[allow(clippy::too_many_arguments)]
fn range_upper_bound(
    part: &[usize],
    o_keys: &[Vec<Value>],
    i: usize,
    _ps: usize,
    pe: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<isize> {
    let cur = &o_keys[part[i]][0];
    if *cur == Value::Null {
        return Ok((pe as isize) - 1);
    }
    for (j, &rj) in part.iter().enumerate().rev() {
        let cand = &o_keys[rj][0];
        if *cand == Value::Null {
            continue;
        }
        if range_in_upper(cand, cur, off, preceding, is_desc)? {
            return Ok(j as isize);
        }
    }
    Ok(-1)
}

/// Whether `cand` is at or after the `RANGE` start bound (`cur - off` for ASC PRECEDING, etc.).
fn range_in_lower(
    cand: &Value,
    cur: &Value,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<bool> {
    let cmp = compare_cand_to_bound(cand, cur, off, preceding, is_desc)?;
    Ok(cmp != Ordering::Less)
}

/// Whether `cand` is at or before the `RANGE` end bound.
fn range_in_upper(
    cand: &Value,
    cur: &Value,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<bool> {
    let cmp = compare_cand_to_bound(cand, cur, off, preceding, is_desc)?;
    Ok(cmp != Ordering::Greater)
}

/// Compares `cand` against the target bound `cur ± off` **in the sort direction** (`ASC` or `DESC`):
/// - `Ordering::Less` means `cand` lies strictly BEFORE the bound in partition order.
/// - `Ordering::Equal` means `cand` lies ON the bound.
/// - `Ordering::Greater` means `cand` lies strictly AFTER the bound in partition order.
fn compare_cand_to_bound(
    cand: &Value,
    cur: &Value,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<Ordering> {
    // Sign of offset applied to `cur` in natural numeric/chronological space:
    // ASC  + PRECEDING => bound = cur - off  (sign = -1)
    // ASC  + FOLLOWING => bound = cur + off  (sign = +1)
    // DESC + PRECEDING => bound = cur + off  (sign = +1)
    // DESC + FOLLOWING => bound = cur - off  (sign = -1)
    let add = preceding == is_desc;

    let raw_cmp = if let (Some(c_us), Some(k_us)) =
        (cand.temporal_micros_i128(), cur.temporal_micros_i128())
    {
        let off_us = match off {
            Value::Text(s) => parse_pg_interval_micros(s)?,
            _ => {
                return Err(Error::InvalidQuery {
                    message:
                        "RANGE with offset PRECEDING/FOLLOWING for temporal types requires an INTERVAL offset"
                            .to_owned(),
                });
            }
        };
        let bound = if add {
            k_us.saturating_add(off_us)
        } else {
            k_us.saturating_sub(off_us)
        };
        c_us.cmp(&bound)
    } else {
        let cf = numeric_to_f64(cand)?;
        let kf = numeric_to_f64(cur)?;
        let of = numeric_to_f64(off)?;
        // Use exact i128 when all three are integer values to avoid precision loss near i64::MAX.
        if let (Some(ci), Some(ki), Some(oi)) = (cand.as_i64(), cur.as_i64(), off.as_i64()) {
            let bound = if add {
                i128::from(ki) + i128::from(oi)
            } else {
                i128::from(ki) - i128::from(oi)
            };
            i128::from(ci).cmp(&bound)
        } else {
            let bound = if add { kf + of } else { kf - of };
            cf.total_cmp(&bound)
        }
    };
    Ok(if is_desc { raw_cmp.reverse() } else { raw_cmp })
}

fn numeric_to_f64(v: &Value) -> Result<f64> {
    v.numeric_to_f64().ok_or_else(|| Error::InvalidQuery {
        message: format!("unsupported RANGE offset value: {v:?}"),
    })
}

/// Parses common PostgreSQL interval text formats (`'7 days'`, `'7 days 00:00:00'`, `'01:30:00'`,
/// `'604800 seconds'`, `'2 hours'`, `'30 mins'`) into microseconds.
fn parse_pg_interval_micros(s: &str) -> Result<i128> {
    const US_PER_SEC: i128 = 1_000_000;
    const US_PER_MIN: i128 = 60 * US_PER_SEC;
    const US_PER_HOUR: i128 = 60 * US_PER_MIN;
    const US_PER_DAY: i128 = 24 * US_PER_HOUR;

    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidQuery {
            message: format!("invalid interval literal {s:?}"),
        });
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let mut total: i128 = 0;
    let mut i = 0usize;
    while i < parts.len() {
        let tok = parts[i];
        if tok.contains(':') {
            let (neg, body) = match tok.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, tok.strip_prefix('+').unwrap_or(tok)),
            };
            let hms: Vec<&str> = body.split(':').collect();
            if hms.len() < 2 || hms.len() > 3 {
                return Err(Error::InvalidQuery {
                    message: format!("invalid interval time component {tok:?}"),
                });
            }
            let h: i128 = hms[0].parse().map_err(|_| Error::InvalidQuery {
                message: format!("invalid interval hours in {tok:?}"),
            })?;
            let m: i128 = hms[1].parse().map_err(|_| Error::InvalidQuery {
                message: format!("invalid interval minutes in {tok:?}"),
            })?;
            let sec_us: i128 = if hms.len() == 3 {
                let sf: f64 = hms[2].parse().map_err(|_| Error::InvalidQuery {
                    message: format!("invalid interval seconds in {tok:?}"),
                })?;
                (sf * 1_000_000.0).round() as i128
            } else {
                0
            };
            let mag = h * US_PER_HOUR + m * US_PER_MIN + sec_us;
            total += if neg { -mag } else { mag };
            i += 1;
            continue;
        }
        let val: f64 = tok.parse().map_err(|_| Error::InvalidQuery {
            message: format!("invalid interval literal {s:?}"),
        })?;
        let unit = parts
            .get(i + 1)
            .copied()
            .unwrap_or("days")
            .to_ascii_lowercase();
        let mult = match unit.as_str() {
            "us" | "usec" | "usecs" | "microsecond" | "microseconds" => 1.0,
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1_000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => US_PER_SEC as f64,
            "m" | "min" | "mins" | "minute" | "minutes" => US_PER_MIN as f64,
            "h" | "hr" | "hrs" | "hour" | "hours" => US_PER_HOUR as f64,
            "d" | "day" | "days" => US_PER_DAY as f64,
            "w" | "week" | "weeks" => (7 * US_PER_DAY) as f64,
            _ => {
                return Err(Error::InvalidQuery {
                    message: format!("unsupported interval unit {unit:?} in {s:?}"),
                });
            }
        };
        total += (val * mult).round() as i128;
        i += if parts.get(i + 1).is_some() { 2 } else { 1 };
    }
    Ok(total)
}
