//! Target-list set-returning function execution (`ProjectSet`: `UNNEST`, `GENERATE_SUBSCRIPTS`,
//! `GENERATE_SERIES`) with PostgreSQL lockstep-zip semantics and query memory metering.

use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundOrderTarget, BoundProjection, BoundSelect, ColumnBinding, ExprType, ScopeId, SlotId,
    TypedExpr, contains_srf, is_srf_func,
};

use crate::aggregate;
use crate::expr::{self, Env};
use crate::select::{self, SelectPlan, Source, covered};
use crate::storage::Storage;

/// Maximum rows emitted by a single `generate_series` invocation.
const SERIES_MAX_ROWS: usize = 1_000_000;

/// One deduplicated set-returning function call extracted from a `SELECT` target list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SrfCall {
    pub(crate) name: String,
    pub(crate) args: Vec<TypedExpr>,
    pub(crate) out_type: DataType,
}

/// Physical `ProjectSet` operator expanding target-list set-returning functions in lockstep
/// per input row (padding shorter SRFs with `NULL` and emitting zero rows when all SRFs are empty).
#[derive(Clone, Debug)]
pub(crate) struct ProjectSet {
    input: SelectPlan,
    calls: Vec<SrfCall>,
    output_types: Vec<DataType>,
}

/// Whether `s` contains any set-returning function in its select list or `ORDER BY`.
pub(crate) fn has_srfs(s: &BoundSelect) -> bool {
    s.projections.iter().any(|p| contains_srf(&p.expr))
        || s.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => contains_srf(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}

/// Plans a `SELECT` containing one or more target-list set-returning functions (optionally on
/// top of aggregation).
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
    let mut calls: Vec<SrfCall> = Vec::new();
    for out in &mut outputs {
        extract_srfs(out, base_width, scope_id, &mut calls);
    }
    if calls.is_empty() {
        return None;
    }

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
        if !call.args.iter().all(covered) {
            return None;
        }
    }

    let mut output_types = base_types;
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
        Source::ProjectSet(Box::new(ProjectSet {
            input: base_plan,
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

fn extract_srfs(
    expr: &mut TypedExpr,
    base_width: usize,
    scope_id: ScopeId,
    calls: &mut Vec<SrfCall>,
) {
    if let TypedExpr::Func { name, args, ty } = expr
        && is_srf_func(name)
    {
        let out_type = ty.as_data_type().unwrap_or(match name.as_str() {
            "GENERATE_SUBSCRIPTS" => DataType::Int32,
            "GENERATE_SERIES" => DataType::Int64,
            _ => DataType::Text,
        });
        let call = SrfCall {
            name: name.clone(),
            args: args.clone(),
            out_type,
        };
        let idx = match calls.iter().position(|c| c == &call) {
            Some(i) => i,
            None => {
                calls.push(call);
                calls.len() - 1
            }
        };
        *expr = TypedExpr::Column(ColumnBinding {
            scope: scope_id,
            slot: SlotId(base_width + idx),
            depth: 0,
            data_type: out_type,
        });
        return;
    }
    expr.for_each_child_mut(|c| extract_srfs(c, base_width, scope_id, calls));
}

impl ProjectSet {
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let names: Vec<String> = self
            .calls
            .iter()
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        out.push(format!("ProjectSet [{}]", names.join(", ")));
        self.input.explain_input(env, storage, None, out)
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.input.tables()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.input.calls(names)
            || self
                .calls
                .iter()
                .any(|c| c.args.iter().any(|a| select::calls_expr(a, names)))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.input.number_scans(next);
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let input = self.input.run(env, storage)?;
        Ok(Box::new(ProjectSetIter {
            plan: self,
            env,
            input,
            pending_batch: None,
            pending_row: 0,
            cur_base: Vec::new(),
            cur_expanded: Vec::new(),
            cur_pos: 0,
            cur_len: 0,
            cur_held: Reservation::new(env.rc),
        }))
    }
}

struct ProjectSetIter<'a> {
    plan: &'a ProjectSet,
    env: Env<'a>,
    input: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    pending_batch: Option<ResultBatch>,
    pending_row: usize,
    cur_base: Vec<Value>,
    cur_expanded: Vec<Vec<Value>>,
    cur_pos: usize,
    cur_len: usize,
    cur_held: Reservation<'a>,
}

impl<'a> ProjectSetIter<'a> {
    fn next_input_row(&mut self) -> Result<Option<Vec<Value>>> {
        loop {
            if let Some(batch) = &self.pending_batch {
                if self.pending_row < batch.len() {
                    let row_idx = self.pending_row;
                    self.pending_row += 1;
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(row_idx)).collect();
                    return Ok(Some(row));
                }
                self.pending_batch = None;
                self.pending_row = 0;
            }
            match self.input.next() {
                Some(Ok(b)) => {
                    if !b.is_empty() {
                        self.pending_batch = Some(b);
                        self.pending_row = 0;
                    }
                }
                Some(Err(e)) => return Err(e),
                None => return Ok(None),
            }
        }
    }

    fn advance_source_row(&mut self) -> Result<bool> {
        self.cur_held = Reservation::new(self.env.rc);
        self.cur_expanded.clear();
        self.cur_base.clear();
        self.cur_pos = 0;
        self.cur_len = 0;
        while let Some(base_row) = self.next_input_row()? {
            self.env.rc.check_cancel()?;
            let mut expanded = Vec::with_capacity(self.plan.calls.len());
            let mut max_len = 0usize;
            for call in &self.plan.calls {
                let vals = eval_srf_call(call, &base_row, &self.env, &mut self.cur_held)?;
                max_len = max_len.max(vals.len());
                expanded.push(vals);
            }
            if max_len == 0 {
                self.cur_held = Reservation::new(self.env.rc);
                continue;
            }
            self.cur_base = base_row;
            self.cur_expanded = expanded;
            self.cur_pos = 0;
            self.cur_len = max_len;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Iterator for ProjectSetIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut cols: Vec<Column> = self
            .plan
            .output_types
            .iter()
            .map(|t| Column::with_capacity(*t, 16))
            .collect();
        let mut count = 0usize;
        while count < select::OUT_BATCH_ROWS {
            if self.cur_pos >= self.cur_len {
                match self.advance_source_row() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => return Some(Err(e)),
                }
            }
            if (count & 63) == 0
                && let Err(e) = self.env.rc.check_cancel()
            {
                return Some(Err(e));
            }
            let k = self.cur_pos;
            self.cur_pos += 1;
            let base_len = self.cur_base.len();
            for (c, v) in cols[..base_len].iter_mut().zip(&self.cur_base) {
                if let Err(message) = c.try_push(v) {
                    return Some(Err(Error::InvalidQuery { message }));
                }
            }
            for (idx, exp) in self.cur_expanded.iter().enumerate() {
                let v = exp.get(k).unwrap_or(&Value::Null);
                if let Err(message) = cols[base_len + idx].try_push(v) {
                    return Some(Err(Error::InvalidQuery { message }));
                }
            }
            count += 1;
        }
        if count == 0 {
            None
        } else {
            Some(Ok(ResultBatch::new(cols)))
        }
    }
}

fn eval_srf_call(
    call: &SrfCall,
    row: &[Value],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut vals = Vec::with_capacity(call.args.len());
    for a in &call.args {
        vals.push(expr::eval_row(a, row, &[], env)?);
    }
    match call.name.as_str() {
        "UNNEST" => {
            if vals.len() != 1 {
                return Err(Error::InvalidQuery {
                    message: "UNNEST requires 1 argument".into(),
                });
            }
            let elem_dt = call
                .args
                .first()
                .and_then(|a| a.describe_data_type())
                .and_then(DataType::array_elem)
                .unwrap_or(call.out_type);
            let items = match &vals[0] {
                Value::Array(a) => a.decode_values(),
                Value::Text(raw) => rizzdb_core::array::parse_pg_array_values(raw, elem_dt)?,
                _ => return Ok(Vec::new()),
            };
            if env.rc.metered() {
                let bytes: usize = items.iter().map(|v| value_bytes(v) + 16).sum();
                held.grow(bytes)?;
            }
            Ok(items)
        }
        "GENERATE_SUBSCRIPTS" => {
            if !(2..=3).contains(&vals.len()) {
                return Err(Error::InvalidQuery {
                    message: "GENERATE_SUBSCRIPTS requires 2 or 3 arguments".into(),
                });
            }
            let Some(dim) = vals[1].as_i64() else {
                return Ok(Vec::new());
            };
            let reverse = match vals.get(2) {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(Value::Null) => return Ok(Vec::new()),
                Some(_) => {
                    return Err(Error::InvalidQuery {
                        message: "GENERATE_SUBSCRIPTS reverse argument must be boolean".into(),
                    });
                }
            };
            let Ok(dim_i32) = i32::try_from(dim) else {
                return Ok(Vec::new());
            };
            let subs: Vec<i32> = match &vals[0] {
                Value::Array(a) => match (a.dim_lower(dim_i32), a.dim_upper(dim_i32)) {
                    (Some(lo), Some(hi)) => {
                        if reverse {
                            (lo..=hi).rev().collect()
                        } else {
                            (lo..=hi).collect()
                        }
                    }
                    _ => Vec::new(),
                },
                Value::Text(raw) => rizzdb_core::array::array_subscripts(raw, dim_i32, reverse)?,
                _ => return Ok(Vec::new()),
            };
            if env.rc.metered() {
                held.grow(subs.len().saturating_mul(24))?;
            }
            Ok(subs.into_iter().map(Value::Int32).collect())
        }
        "GENERATE_SERIES" => eval_generate_series_vec(&vals, call.out_type, env, held),
        other => Err(Error::InvalidQuery {
            message: format!("unsupported set-returning function {other:?}"),
        }),
    }
}

fn eval_generate_series_vec(
    values: &[Value],
    col_type: DataType,
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    if !(2..=3).contains(&values.len()) {
        return Err(Error::InvalidQuery {
            message: "GENERATE_SERIES requires 2 or 3 arguments".into(),
        });
    }
    if let Some(scale) = col_type.decimal_scale() {
        let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
        let (Some(start), Some(stop), Some(step)) = (
            values[0].to_decimal(),
            values[1].to_decimal(),
            step_val.to_decimal(),
        ) else {
            return Ok(Vec::new());
        };
        if step.units() == 0 {
            return Err(Error::InvalidParameterValue {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        let step_pos = step.units() > 0;
        let mut out = Vec::new();
        let mut cur = start;
        loop {
            let ord = cur.cmp_mixed(stop);
            if (step_pos && ord == std::cmp::Ordering::Greater)
                || (!step_pos && ord == std::cmp::Ordering::Less)
            {
                break;
            }
            if out.len() >= SERIES_MAX_ROWS {
                return Err(Error::InvalidQuery {
                    message: "generate_series exceeded row limit".into(),
                });
            }
            if (out.len() & 255) == 0 {
                env.rc.check_cancel()?;
            }
            let scaled = cur.rescale(scale)?;
            if env.rc.metered() {
                held.grow(32)?;
            }
            out.push(Value::from_decimal(scaled));
            match cur.checked_add_mixed(step) {
                Ok(n) => cur = n,
                Err(_) => break,
            }
        }
        return Ok(out);
    }

    let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
    let (Some(start), Some(stop), Some(step)) =
        (values[0].as_i64(), values[1].as_i64(), step_val.as_i64())
    else {
        return Ok(Vec::new());
    };
    if step == 0 {
        return Err(Error::InvalidParameterValue {
            message: "step size cannot equal zero in generate_series".into(),
        });
    }
    let step_pos = step > 0;
    let mut out = Vec::new();
    let mut cur = start;
    loop {
        if (step_pos && cur > stop) || (!step_pos && cur < stop) {
            break;
        }
        if out.len() >= SERIES_MAX_ROWS {
            return Err(Error::InvalidQuery {
                message: "generate_series exceeded row limit".into(),
            });
        }
        if (out.len() & 255) == 0 {
            env.rc.check_cancel()?;
        }
        if env.rc.metered() {
            held.grow(24)?;
        }
        let v = if col_type == DataType::Int32 {
            Value::Int32(i32::try_from(cur).map_err(|_| Error::NumericOverflow)?)
        } else {
            Value::Int64(cur)
        };
        out.push(v);
        match cur.checked_add(step) {
            Some(n) => cur = n,
            None => break,
        }
    }
    Ok(out)
}
