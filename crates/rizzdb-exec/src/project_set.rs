//! Target-list set-returning function execution (`ProjectSet`: `UNNEST`, `GENERATE_SUBSCRIPTS`,
//! `GENERATE_SERIES`) with PostgreSQL lockstep-zip semantics and query memory metering.

use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundOrderTarget, BoundSelect, ColumnBinding, ScopeId, SlotId, TypedExpr, contains_srf,
    is_srf_func,
};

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
    let (base_plan, base_types, mut outputs) = crate::post_proj::plan_base_and_outputs(s)?;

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

    let sort = crate::post_proj::build_order_sort(s, columns.len());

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
            "JSONB_ARRAY_ELEMENTS" | "JSON_ARRAY_ELEMENTS" => DataType::Json,
            _ => DataType::Text,
        });
        let call = SrfCall {
            name: name.clone(),
            args: args.clone(),
            out_type,
        };
        let is_volatile = call.args.iter().any(TypedExpr::is_volatile);
        let idx = if is_volatile {
            calls.push(call);
            calls.len() - 1
        } else {
            match calls.iter().position(|c| c == &call) {
                Some(i) => i,
                None => {
                    calls.push(call);
                    calls.len() - 1
                }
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
            || self.calls.iter().any(|c| {
                names.iter().any(|n| c.name.eq_ignore_ascii_case(n))
                    || c.args.iter().any(|a| select::calls_expr(a, names))
            })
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

    fn has_buffered_input_row(&self) -> bool {
        self.pending_batch
            .as_ref()
            .is_some_and(|b| self.pending_row < b.len())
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
        let mut out = crate::spill::MeteredBatchBuilder::new(&self.plan.output_types, self.env.rc);
        let mut cur_base_charged = false;
        while !out.is_full() {
            if self.cur_pos >= self.cur_len {
                if !self.has_buffered_input_row() && !out.can_pull_upstream() {
                    break;
                }
                match self.advance_source_row() {
                    Ok(true) => {
                        cur_base_charged = false;
                    }
                    Ok(false) => break,
                    Err(e) => return Some(Err(e)),
                }
            }
            if (out.len() & 63) == 0
                && let Err(e) = self.env.rc.check_cancel()
            {
                return Some(Err(e));
            }
            let k = self.cur_pos;
            let mut payload_bytes = 0usize;
            if !cur_base_charged {
                for v in &self.cur_base {
                    payload_bytes = payload_bytes.saturating_add(value_bytes(v));
                }
            }
            for exp in &self.cur_expanded {
                if let Some(v) = exp.get(k) {
                    payload_bytes = payload_bytes.saturating_add(value_bytes(v));
                }
            }
            match out.try_reserve(payload_bytes) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => return Some(Err(e)),
            }
            cur_base_charged = true;
            self.cur_pos += 1;
            if let Err(e) = out.push_base_and_expanded(&self.cur_base, &self.cur_expanded, k) {
                return Some(Err(e));
            }
        }
        out.finish().map(Ok)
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
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "UNNEST requires 1 argument".into(),
                });
            }
            let elem_dt = call
                .args
                .first()
                .and_then(|a| a.describe_data_type())
                .and_then(DataType::array_elem)
                .unwrap_or(call.out_type);
            let metered = env.rc.metered();
            let items = match &vals[0] {
                Value::Array(a) => {
                    let card = a.cardinality();
                    let est = a.byte_len().saturating_add(card.saturating_mul(24));
                    if metered {
                        held.grow(est)?;
                    }
                    let mut out = Vec::with_capacity(card.min(1 << 16));
                    for (idx, v) in a.iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            env.rc.check_cancel()?;
                        }
                        out.push(v);
                    }
                    if metered {
                        let actual: usize = out.iter().map(|v| value_bytes(v) + 16).sum();
                        if actual > est {
                            held.grow(actual - est)?;
                        }
                    }
                    out
                }
                Value::Text(raw) => {
                    env.rc.check_cancel()?;
                    let pre = raw.len().saturating_mul(2).saturating_add(64);
                    if metered {
                        held.grow(pre)?;
                    }
                    let out = rizzdb_core::array::parse_pg_array_values(raw, elem_dt)?;
                    if metered {
                        let actual: usize = out.iter().map(|v| value_bytes(v) + 16).sum();
                        if actual > pre {
                            held.grow(actual - pre)?;
                        }
                    }
                    out
                }
                _ => return Ok(Vec::new()),
            };
            Ok(items)
        }
        "JSONB_ARRAY_ELEMENTS"
        | "JSON_ARRAY_ELEMENTS"
        | "JSONB_ARRAY_ELEMENTS_TEXT"
        | "JSON_ARRAY_ELEMENTS_TEXT"
        | "JSONB_OBJECT_KEYS"
        | "JSON_OBJECT_KEYS" => {
            if vals.len() != 1 {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("{} requires 1 argument", call.name),
                });
            }
            let Value::Json(j) = &vals[0] else {
                return match &vals[0] {
                    Value::Null => Ok(Vec::new()),
                    other => Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::DatatypeMismatch,
                        format!(
                            "{} expects jsonb argument, found {:?}",
                            call.name,
                            DataType::of_literal(other)
                        ),
                    )),
                };
            };
            let metered = env.rc.metered();
            if metered {
                held.grow(j.as_str().len().saturating_mul(2))?;
            }
            let out: Vec<Value> = match call.name.as_str() {
                "JSONB_ARRAY_ELEMENTS" | "JSON_ARRAY_ELEMENTS" => {
                    rizzdb_core::json::json_array_elements(j.as_str(), false)?
                }
                "JSONB_ARRAY_ELEMENTS_TEXT" | "JSON_ARRAY_ELEMENTS_TEXT" => {
                    rizzdb_core::json::json_array_elements(j.as_str(), true)?
                }
                _ => rizzdb_core::json::json_object_keys(j.as_str())?
                    .into_iter()
                    .map(|k| Value::text(&k))
                    .collect(),
            };
            if metered {
                let actual: usize = out.iter().map(|v| value_bytes(v) + 16).sum();
                if actual > j.as_str().len().saturating_mul(2) {
                    held.grow(actual - j.as_str().len().saturating_mul(2))?;
                }
            }
            Ok(out)
        }
        "GENERATE_SUBSCRIPTS" => {
            if !(2..=3).contains(&vals.len()) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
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
                        kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                        message: "GENERATE_SUBSCRIPTS reverse argument must be boolean".into(),
                    });
                }
            };
            let Ok(dim_i32) = i32::try_from(dim) else {
                return Ok(Vec::new());
            };
            let metered = env.rc.metered();
            match &vals[0] {
                Value::Array(a) => match (a.dim_lower(dim_i32), a.dim_upper(dim_i32)) {
                    (Some(lo), Some(hi)) if lo <= hi => {
                        let count = usize::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap_or(0);
                        if metered {
                            held.grow(count.saturating_mul(24))?;
                        }
                        let mut out = Vec::with_capacity(count.min(1 << 16));
                        if reverse {
                            for (idx, v) in (lo..=hi).rev().enumerate() {
                                if (idx & 0x3ff) == 0 {
                                    env.rc.check_cancel()?;
                                }
                                out.push(Value::Int32(v));
                            }
                        } else {
                            for (idx, v) in (lo..=hi).enumerate() {
                                if (idx & 0x3ff) == 0 {
                                    env.rc.check_cancel()?;
                                }
                                out.push(Value::Int32(v));
                            }
                        }
                        Ok(out)
                    }
                    _ => Ok(Vec::new()),
                },
                Value::Text(raw) => {
                    env.rc.check_cancel()?;
                    let pre = raw.len().saturating_add(64);
                    if metered {
                        held.grow(pre)?;
                    }
                    let subs = rizzdb_core::array::array_subscripts(raw, dim_i32, reverse)?;
                    let actual = subs.len().saturating_mul(24);
                    if metered && actual > pre {
                        held.grow(actual - pre)?;
                    }
                    let mut out = Vec::with_capacity(subs.len().min(1 << 16));
                    for (idx, v) in subs.into_iter().enumerate() {
                        if (idx & 0x3ff) == 0 {
                            env.rc.check_cancel()?;
                        }
                        out.push(Value::Int32(v));
                    }
                    Ok(out)
                }
                _ => Ok(Vec::new()),
            }
        }
        "GENERATE_SERIES" => eval_generate_series_vec(&vals, call.out_type, env, held),
        other => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "GENERATE_SERIES requires 2 or 3 arguments".into(),
        });
    }
    if col_type.is_timestamp_like() {
        let tz = env.rc.time_zone();
        let Some((start, stop, step)) =
            Value::parse_temporal_series_args_in_tz(values, col_type, tz)?
        else {
            return Ok(Vec::new());
        };
        let step_pos = step.span_micros() > 0;
        let mut out = Vec::new();
        let mut cur = start;
        loop {
            if (step_pos && cur > stop) || (!step_pos && cur < stop) {
                break;
            }
            if out.len() >= SERIES_MAX_ROWS {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "generate_series exceeded row limit".into(),
                });
            }
            if (out.len() & 255) == 0 {
                env.rc.check_cancel()?;
            }
            if env.rc.metered() {
                held.grow(24)?;
            }
            out.push(Value::from_timestamp_for(col_type, cur));
            match Value::step_temporal_for(col_type, cur, step, tz) {
                Ok(n) => cur = n,
                Err(_) => break,
            }
        }
        return Ok(out);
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
                    kind: rizzdb_core::QueryErrorKind::Syntax,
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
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
