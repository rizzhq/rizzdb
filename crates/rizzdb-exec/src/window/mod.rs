//! Modular, streaming, and spillable window function execution (`ROW_NUMBER`, `RANK`,
//! `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`,
//! `LAST_VALUE`, `NTH_VALUE`, and windowed aggregates `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` with
//! `ROWS`/`RANGE`/`GROUPS` frames and `FILTER (WHERE ...)`).
//!
//! Follows PostgreSQL's `nodeWindowAgg.c` pipeline model: each distinct `(PARTITION BY, ORDER BY)`
//! specification is a streaming [`WindowSpecStream`] stage backed by external [`crate::spill::RunSorter`]
//! and a spillable per-partition spool.

mod eval;
pub(crate) mod frame;
mod sliding;
mod spilled;
pub(crate) mod spilled_frames;
mod spool;

use rizzdb_core::{DataType, Result, ResultBatch, TableId};
use rizzdb_sql::{
    BoundOrderTarget, BoundSelect, BoundWindowSpec, ColumnBinding, ScopeId, SlotId, TypedExpr,
    WindowFrameBound, WindowFunc, contains_window,
};

use crate::expr::Env;
use crate::post_proj::{build_order_sort, plan_base_and_outputs};
use crate::select::{self, SelectPlan, Source, covered};
use crate::storage::Storage;

use self::spool::WindowSpecStream;

/// One deduplicated window function call extracted from a `SELECT` target list or `ORDER BY`.
#[derive(Clone, Debug, PartialEq)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct WindowCall {
    pub(crate) func: WindowFunc,
    pub(crate) args: Vec<TypedExpr>,
    pub(crate) filter: Option<TypedExpr>,
    pub(crate) over: BoundWindowSpec,
    pub(crate) out_type: DataType,
}

/// Physical `Window` operator streaming partitions through one [`WindowSpecStream`] per unique
/// `(PARTITION BY, ORDER BY)` specification.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Window {
    input: SelectPlan,
    base_types: Vec<DataType>,
    calls: Vec<WindowCall>,
    output_types: Vec<DataType>,
}

/// Returns `true` if `s` contains any window function in its `SELECT` list or `ORDER BY`.
pub(crate) fn has_windows(s: &BoundSelect) -> bool {
    s.projections.iter().any(|p| contains_window(&p.expr))
        || s.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => contains_window(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}

/// Plans a `SELECT` containing one or more window functions (optionally on top of aggregation).
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let (base_plan, base_types, mut outputs) = plan_base_and_outputs(s)?;

    let base_width = base_types.len();
    let scope_id = s.input_scope.scope_id;
    let mut calls: Vec<WindowCall> = Vec::new();
    for out in &mut outputs {
        extract_windows(out, base_width, scope_id, &mut calls);
    }
    if calls.is_empty() || !all_covered(s, &outputs, &calls) {
        return None;
    }

    let mut output_types = base_types.clone();
    output_types.extend(calls.iter().map(|c| c.out_type));
    let sort = build_order_sort(s, columns.len());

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

fn all_covered(s: &BoundSelect, outputs: &[TypedExpr], calls: &[WindowCall]) -> bool {
    let top_ok = outputs
        .iter()
        .chain(s.limit_expr.iter())
        .chain(s.offset_expr.iter())
        .all(covered);
    if !top_ok {
        return false;
    }
    calls.iter().all(call_covered)
}

fn call_covered(call: &WindowCall) -> bool {
    let exprs_ok = call
        .args
        .iter()
        .chain(call.filter.iter())
        .chain(call.over.partition_by.iter())
        .chain(call.over.order_by.iter().map(|o| &o.expr))
        .all(covered);
    if !exprs_ok {
        return false;
    }
    let Some(frame) = &call.over.frame else {
        return true;
    };
    [&frame.start, &frame.end].into_iter().all(|b| match b {
        WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => covered(e),
        _ => true,
    })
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
        let volatile = call.args.iter().any(TypedExpr::is_volatile)
            || call.filter.as_ref().is_some_and(TypedExpr::is_volatile)
            || call.over.partition_by.iter().any(TypedExpr::is_volatile)
            || call.over.order_by.iter().any(|o| o.expr.is_volatile())
            || call
                .over
                .frame
                .as_ref()
                .is_some_and(|f| f.start.is_volatile() || f.end.is_volatile());
        let idx = if volatile {
            calls.push(call);
            calls.len() - 1
        } else {
            match calls.iter().position(|c| *c == call) {
                Some(p) => p,
                None => {
                    calls.push(call);
                    calls.len() - 1
                }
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
        let bound_calls = |b: &rizzdb_sql::WindowFrameBound| match b {
            rizzdb_sql::WindowFrameBound::Preceding(e)
            | rizzdb_sql::WindowFrameBound::Following(e) => crate::select::calls_expr(e, names),
            rizzdb_sql::WindowFrameBound::UnboundedPreceding
            | rizzdb_sql::WindowFrameBound::CurrentRow
            | rizzdb_sql::WindowFrameBound::UnboundedFollowing => false,
        };
        self.calls.iter().any(|c| {
            c.args
                .iter()
                .chain(c.filter.iter())
                .chain(c.over.partition_by.iter())
                .chain(c.over.order_by.iter().map(|o| &o.expr))
                .any(|e| crate::select::calls_expr(e, names))
                || c.over
                    .frame
                    .as_ref()
                    .is_some_and(|f| bound_calls(&f.start) || bound_calls(&f.end))
        })
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.input.number_scans(next);
    }

    /// Executes the window operator as a pipeline of streaming, spillable [`WindowSpecStream`]
    /// stages (one per unique `(PARTITION BY, ORDER BY)` specification).
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let groups = group_by_spec(&self.calls);
        let mut stream: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> =
            self.input.run(env, storage)?;
        let mut cur_types = self.base_types.clone();
        let mut emitted_order: Vec<usize> = Vec::with_capacity(self.calls.len());

        for group in groups {
            let stage_base_width = cur_types.len();
            let stage_calls: Vec<WindowCall> =
                group.iter().map(|&idx| self.calls[idx].clone()).collect();
            for &idx in &group {
                cur_types.push(self.calls[idx].out_type);
                emitted_order.push(idx);
            }
            let stage = WindowSpecStream::open(
                stream,
                stage_base_width,
                stage_calls,
                cur_types.clone(),
                env,
                storage,
            )?;
            stream = Box::new(stage);
        }

        let needs_reorder = emitted_order
            .iter()
            .enumerate()
            .any(|(pos, &idx)| pos != idx);
        if !needs_reorder {
            return Ok(stream);
        }

        // Zero-copy column permutation restoring `[base_cols..., call_0, call_1, ...]`.
        let base_width = self.base_types.len();
        let mut perm = Vec::with_capacity(self.output_types.len());
        perm.extend(0..base_width);
        let mut call_pos = vec![0usize; self.calls.len()];
        for (stage_pos, &call_idx) in emitted_order.iter().enumerate() {
            call_pos[call_idx] = base_width + stage_pos;
        }
        perm.extend(call_pos);

        Ok(Box::new(stream.map(move |batch_res| {
            let batch = batch_res?;
            let cols = batch.into_columns();
            let reordered = perm.iter().map(|&i| cols[i].clone()).collect();
            Ok(ResultBatch::new(reordered))
        })))
    }
}

fn spec_is_volatile(over: &BoundWindowSpec) -> bool {
    over.partition_by.iter().any(TypedExpr::is_volatile)
        || over.order_by.iter().any(|o| o.expr.is_volatile())
}

fn group_by_spec(calls: &[WindowCall]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, call) in calls.iter().enumerate() {
        if spec_is_volatile(&call.over) {
            groups.push(vec![idx]);
            continue;
        }
        if let Some(g) = groups.iter_mut().find(|g| {
            let first = &calls[g[0]];
            !spec_is_volatile(&first.over)
                && first.over.partition_by == call.over.partition_by
                && first.over.order_by == call.over.order_by
        }) {
            g.push(idx);
        } else {
            groups.push(vec![idx]);
        }
    }
    groups
}
