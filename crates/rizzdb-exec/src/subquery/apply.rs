//! Correlated subquery `Apply` and `CorrelatedLeftJoin` operators with volatility-guarded
//! memoization and strict RAII `Reservation` ownership.

use rizzdb_core::FoldMap;

use rizzdb_core::{Column, DataType, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundFrom, BoundProjection, BoundSelect, ColumnBinding, ExprType, JoinKind, ScopeId, SlotId,
    TypedExpr,
};

use crate::expr::Env;
use crate::select;
use crate::storage::Storage;

use super::cte::{for_each_expr_mut, subquery_mut, subquery_of};
use super::split::{
    correlated_type, has_correlated, is_apply_subquery, needs_apply_eval, pull_correlated_guarded,
};
use super::{Kind, Statement, Sub, plan};

/// Subqueries that read outer columns (or guarded/volatile uncorrelated subqueries), run once per
/// distinct outer value (unless volatile): their outer columns are parameters after the
/// statement's own. Pulled volatile guard expressions run once per row alongside them so short-
/// circuit conditions are never evaluated twice.
#[derive(Clone, Debug)]
pub(crate) struct Apply {
    pub(crate) input: Option<Box<Statement>>,
    pub(crate) steps: Vec<ApplyStep>,
}

#[derive(Clone, Debug)]
pub(crate) enum ApplyStep {
    Sub(Correlated),
    Expr {
        expr: TypedExpr,
        guard: Option<TypedExpr>,
        data_type: DataType,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Correlated {
    pub(crate) sub: Sub,
    pub(crate) sub_scans: usize,
    pub(crate) outer: Vec<usize>,
    pub(crate) own_params: usize,
    pub(crate) guard: Option<TypedExpr>,
    pub(crate) lhs: Option<super::row_in::CorrelatedInLhs>,
    pub(crate) volatile: bool,
}

fn guarded_volatile_expr(e: &TypedExpr) -> Option<(Option<&TypedExpr>, &TypedExpr)> {
    match e {
        TypedExpr::Case {
            operand: None,
            branches,
            else_expr: None,
            ..
        } if branches.len() == 1
            && !has_correlated(&branches[0].0)
            && !has_correlated(&branches[0].1)
            && subquery_of(&branches[0].1).is_none()
            && !crate::decorrelate::has_subquery(&branches[0].0)
            && !crate::decorrelate::has_subquery(&branches[0].1)
            && branches[0].1.is_volatile() =>
        {
            Some((Some(&branches[0].0), &branches[0].1))
        }
        e if !has_correlated(e)
            && subquery_of(e).is_none()
            && !crate::decorrelate::has_subquery(e)
            && e.is_volatile() =>
        {
            Some((None, e))
        }
        _ => None,
    }
}

pub(crate) fn apply_shaped(s: &BoundSelect) -> bool {
    if s.filter.as_ref().is_some_and(needs_apply_eval)
        || s.joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(needs_apply_eval))
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.fetch_with_ties
        || s.distinct
        || !s.distinct_on.is_empty()
        || !s.unions.is_empty()
    {
        return false;
    }
    let width = if s.from.is_none() && s.joins.is_empty() {
        0
    } else {
        let Some(t) = crate::decorrelate::slot_types(s) else {
            return false;
        };
        t.len()
    };
    s.projections.len() > width
        && s.projections
            .iter()
            .enumerate()
            .all(|(i, p)| match &p.expr {
                TypedExpr::Column(b) => i < width && b.depth == 0 && b.slot.0 == i,
                e => {
                    i >= width && (guarded(e, true).is_some() || guarded_volatile_expr(e).is_some())
                }
            })
        && s.projections[width..]
            .iter()
            .any(|p| guarded(&p.expr, false).is_some())
}

/// `s` as an apply when it is its `FROM` columns followed by correlated (or guarded/volatile)
/// subqueries (and any pulled guard expressions/subqueries) and nothing else.
pub(crate) fn apply_of(s: &BoundSelect) -> Option<Apply> {
    if s.filter.as_ref().is_some_and(needs_apply_eval)
        || s.joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(needs_apply_eval))
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.fetch_with_ties
        || s.distinct
        || !s.distinct_on.is_empty()
        || !s.unions.is_empty()
    {
        return None;
    }
    let width = if s.from.is_none() && s.joins.is_empty() {
        0
    } else {
        crate::decorrelate::slot_types(s)?.len()
    };
    if s.projections.len() <= width {
        return None;
    }
    for (i, p) in s.projections[..width].iter().enumerate() {
        match &p.expr {
            TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == i => {}
            _ => return None,
        }
    }
    if !s.projections[width..]
        .iter()
        .any(|p| guarded(&p.expr, false).is_some())
    {
        return None;
    }
    let pulled: Vec<(TypedExpr, DataType)> = s.projections[width..]
        .iter()
        .map(|p| (p.expr.clone(), p.data_type))
        .collect();
    let steps = pulled_to_steps(&pulled, true, false)?;
    if !steps.iter().any(|st| matches!(st, ApplyStep::Sub(_))) {
        return None;
    }
    let input = if width == 0 && s.from.is_none() && s.joins.is_empty() && s.filter.is_none() {
        None
    } else {
        let mut base = s.clone();
        base.projections.truncate(width);
        base.output_schema.truncate(width);
        let columns: Vec<(String, DataType)> = base
            .projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        Some(Box::new(plan(&base, &columns)?))
    };
    Some(Apply { input, steps })
}

/// Converts pulled `(expr, data_type)` items from `split::pull_*` into executable [`ApplyStep`]s.
/// When `allow_uncorrelated` is true, unguarded uncorrelated subqueries are also accepted (used by
/// `CorrelatedLeftJoin` after `plain_on` and by DML `RowExprPlan`). When `normalize_subs` is true,
/// each extracted subquery runs `inline_ctes` + `flatten_derived` + `decorrelate` before planning.
pub(crate) fn pulled_to_steps(
    pulled: &[(TypedExpr, DataType)],
    allow_uncorrelated: bool,
    normalize_subs: bool,
) -> Option<Vec<ApplyStep>> {
    let mut steps = Vec::with_capacity(pulled.len());
    for (e, data_type) in pulled {
        if let Some((guard, inner)) = guarded(e, allow_uncorrelated) {
            let mut sub_node = inner.clone();
            if normalize_subs && let Some(q) = subquery_mut(&mut sub_node) {
                let inlined = super::cte::inline_ctes(q)?;
                *q = inlined;
                super::cte::flatten_derived(q);
                crate::decorrelate::decorrelate(q);
            }
            let mut c = correlated_of(&sub_node)?;
            c.guard = guard.cloned();
            steps.push(ApplyStep::Sub(c));
        } else if let Some((guard, inner)) = guarded_volatile_expr(e) {
            steps.push(ApplyStep::Expr {
                expr: inner.clone(),
                guard: guard.cloned(),
                data_type: *data_type,
            });
        } else {
            return None;
        }
    }
    Some(steps)
}

/// A pulled subquery: `e` itself (correlated, volatile, or any subquery when
/// `allow_uncorrelated`), or `CASE WHEN <guard> THEN <subquery> END`.
fn guarded(e: &TypedExpr, allow_uncorrelated: bool) -> Option<(Option<&TypedExpr>, &TypedExpr)> {
    match e {
        TypedExpr::Case {
            operand: None,
            branches,
            else_expr: None,
            ..
        } if branches.len() == 1
            && subquery_of(&branches[0].1).is_some()
            && !has_correlated(&branches[0].0) =>
        {
            Some((Some(&branches[0].0), &branches[0].1))
        }
        e if (allow_uncorrelated && subquery_of(e).is_some()) || is_apply_subquery(e, false) => {
            Some((None, e))
        }
        _ => None,
    }
}

pub(crate) fn correlated_of(e: &TypedExpr) -> Option<Correlated> {
    let column = correlated_type(e)?;
    let mut e = e.clone();
    // An aggregate of outer columns only is refused at prepare (`check_outer_aggregates`); one
    // that also reads the subquery's own rows aggregates them with the outer values as
    // parameters.
    let body = subquery_mut(&mut e)?;
    let own_params = max_param(body);
    let mut outer = Vec::new();
    let mut ok = true;
    bind_outer(body, 0, own_params, &mut outer, &mut ok);
    if !ok {
        return None;
    }
    let kind = match &e {
        TypedExpr::ScalarSubquery { .. } => Kind::Scalar(ExprType::Known(column)),
        TypedExpr::Exists { negated, .. } => Kind::Exists(*negated),
        TypedExpr::ArraySubquery { .. } => Kind::Array,
        TypedExpr::InSubquery { negated, .. } => Kind::In(*negated),
        TypedExpr::RowInSubquery { negated, .. } => Kind::RowIn(*negated),
        _ => return None,
    };
    // `IN`'s left operand reads the input row: no subquery, no outer column.
    let lhs = match &e {
        TypedExpr::InSubquery { expr, .. } => {
            if !super::row_in::valid_correlated_in_expr(expr) {
                return None;
            }
            Some(super::row_in::CorrelatedInLhs::Scalar(
                expr.as_ref().clone(),
            ))
        }
        TypedExpr::RowInSubquery { exprs, .. } => {
            if !exprs.iter().all(super::row_in::valid_correlated_in_expr) {
                return None;
            }
            Some(super::row_in::CorrelatedInLhs::Row(exprs.clone()))
        }
        _ => None,
    };
    let body = subquery_of(&e)?;
    let volatile = body.is_volatile();
    let body_columns: Vec<(String, DataType)> = body
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let sub_column = body_columns.first().map_or(DataType::Int64, |c| c.1);
    let row_columns: Vec<DataType> = body_columns.iter().map(|c| c.1).collect();
    let mut sub_plan = plan(body, &body_columns)?;
    let mut sub_scans = 0;
    sub_plan.number_scans(&mut sub_scans);
    Some(Correlated {
        sub: Sub {
            kind,
            plan: Box::new(sub_plan),
            column: sub_column,
            row_columns,
        },
        sub_scans,
        outer,
        own_params,
        guard: None,
        lhs,
        volatile,
    })
}

/// The largest parameter index `s` reads, at any depth.
pub(super) fn max_param(s: &BoundSelect) -> usize {
    let mut s = s.clone();
    let mut max = 0;
    visit_selects(&mut s, &mut |q, _| {
        for_each_expr_mut(q, &mut |e| {
            crate::select::walk(e, |n| {
                if let TypedExpr::Param { index, .. } = n {
                    max = max.max(*index);
                }
            });
        });
    });
    max
}

/// Calls `f` on `s` and every statement nested in it, with its nesting below `s`.
fn visit_selects(s: &mut BoundSelect, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    visit_at(s, 0, f);
}

pub(crate) fn visit_at(s: &mut BoundSelect, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    f(s, n);
    for cte in &mut s.ctes {
        visit_at(&mut cte.query, n + 1, f);
        if let Some(rec) = &mut cte.recursive_term {
            visit_at(rec, n + 1, f);
        }
    }
    // A derived table sees no peer `FROM` item: its outer rows start one level further out.
    // A `UNION` arm reads them at the statement's depth.
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        visit_at(query, n + 1, f);
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            visit_at(query, n + 1, f);
        }
    }
    for u in &mut s.unions {
        visit_at(&mut u.select, n, f);
    }
    for_each_expr_mut(s, &mut |e| nested_selects(e, n + 1, f));
}

fn nested_selects(e: &mut TypedExpr, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    if let Some(q) = subquery_mut(e) {
        visit_at(q, n, f);
    }
    e.for_each_child_mut(|c| nested_selects(c, n, f));
}

/// Replaces each read of the applying statement's row in `s` (nesting `n` below the
/// subquery) by a parameter after `own`; `outer` collects the slots read. Clears `ok` on a read
/// further out.
pub(super) fn bind_outer(
    s: &mut BoundSelect,
    n: u16,
    own: usize,
    outer: &mut Vec<usize>,
    ok: &mut bool,
) {
    visit_at(s, n, &mut |q, n| {
        for_each_expr_mut(q, &mut |e| bind_expr(e, n, own, outer, ok));
        q.outer_refs.retain(|b| b.depth != n + 1);
        if q.outer_refs.iter().any(|b| b.depth > n + 1) {
            *ok = false;
        }
    });
}

fn bind_expr(e: &mut TypedExpr, n: u16, own: usize, outer: &mut Vec<usize>, ok: &mut bool) {
    if let TypedExpr::Column(b) = e {
        if b.depth == n + 1 {
            let slot = b.slot.0;
            let k = match outer.iter().position(|&s| s == slot) {
                Some(k) => k,
                None => {
                    outer.push(slot);
                    outer.len() - 1
                }
            };
            *e = TypedExpr::Param {
                index: own + k + 1,
                ty: ExprType::Known(b.data_type),
            };
        } else if b.depth > n + 1 {
            *ok = false;
        }
        return;
    }
    // Subquery bodies are visited as statements of their own.
    e.for_each_child_mut(|c| bind_expr(c, n, own, outer, ok));
}

/// What a correlated subquery yields for one set of outer values: its value, or for `IN` the
/// membership test of its rows.
#[derive(Clone)]
pub(crate) enum Memo {
    Value(Value),
    In(TypedExpr),
}

fn expr_calls_any(e: &TypedExpr, names: &[&str]) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| {
        if let TypedExpr::Func { name, .. } = n {
            found |= names.iter().any(|w| name.eq_ignore_ascii_case(w));
        }
    });
    found
}

impl ApplyStep {
    fn data_type(&self) -> DataType {
        match self {
            Self::Sub(c) => c.sub_type(),
            Self::Expr { data_type, .. } => *data_type,
        }
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Sub(c) => {
                c.sub.plan.calls(names)
                    || c.lhs.as_ref().is_some_and(|lhs| match lhs {
                        super::row_in::CorrelatedInLhs::Scalar(e) => expr_calls_any(e, names),
                        super::row_in::CorrelatedInLhs::Row(es) => {
                            es.iter().any(|e| expr_calls_any(e, names))
                        }
                    })
                    || c.guard.as_ref().is_some_and(|g| expr_calls_any(g, names))
            }
            Self::Expr { expr, guard, .. } => {
                expr_calls_any(expr, names)
                    || guard.as_ref().is_some_and(|g| expr_calls_any(g, names))
            }
        }
    }

    pub(crate) fn number_scans(&mut self, _next: &mut usize) {
        if let Self::Sub(c) = self {
            let mut n = 0;
            c.sub.plan.number_scans(&mut n);
            c.sub_scans = n;
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Sub(c) => c.sub.plan.tables(),
            Self::Expr { .. } => Box::new(std::iter::empty()),
        }
    }

    pub(crate) fn eval_row(
        &self,
        memo: &mut FoldMap<Vec<Value>, Memo>,
        row: &[Value],
        env: Env<'_>,
        storage: &dyn Storage,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        match self {
            Self::Sub(c) => c.eval_row(memo, row, env, storage, held),
            Self::Expr { expr, guard, .. } => {
                if let Some(g) = guard {
                    let taken = crate::expr::eval_row(g, row, &[], &env)?;
                    if !crate::expr::expect_bool_condition(taken, "CASE WHEN")? {
                        return Ok(Value::Null);
                    }
                }
                crate::expr::eval_row(expr, row, &[], &env)
            }
        }
    }
}

pub(super) fn explain_inner_params(
    outer_params: &[Value],
    own_params: usize,
    outer_count: usize,
) -> Vec<Value> {
    let total = own_params + outer_count;
    let mut params = Vec::with_capacity(total.min(4096));
    let keep = outer_params.len().min(own_params);
    params.extend_from_slice(&outer_params[..keep]);
    // alloc-bounded: O(schema) query param count (<= Limit::ParamIndex)
    params.resize(total, Value::Null);
    params
}

pub(super) fn explain_steps(
    steps: &[ApplyStep],
    env: &Env<'_>,
    storage: &dyn Storage,
    out: &mut crate::explain::Lines,
) -> Result<()> {
    let mut sub_idx = 0usize;
    for s in steps {
        if let ApplyStep::Sub(c) = s {
            out.push(format!("SubPlan #{sub_idx}"));
            sub_idx += 1;
            let params = explain_inner_params(&env.params, c.own_params, c.outer.len());
            let scans = crate::scan_cells(c.sub_scans);
            let inner_env = Env {
                params: crate::expr::EnvRef::Borrowed(&params),
                scans: crate::expr::EnvRef::Borrowed(&scans),
                ..env.clone()
            };
            out.nest(|o| c.sub.plan.explain(&inner_env, storage, None, o))?;
        }
    }
    Ok(())
}

impl Apply {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.input.as_deref().is_some_and(|i| i.calls(names))
            || self.steps.iter().any(|s| s.calls(names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        if let Some(input) = &mut self.input {
            input.number_scans(next);
        }
        for s in &mut self.steps {
            s.number_scans(next);
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.input
            .as_deref()
            .is_some_and(Statement::limit_without_order)
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        let input_tables: Box<dyn Iterator<Item = TableId> + '_> = match &self.input {
            Some(input) => input.tables(),
            None => Box::new(std::iter::empty()),
        };
        Box::new(input_tables.chain(self.steps.iter().flat_map(ApplyStep::tables)))
    }

    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let sub_count = self
            .steps
            .iter()
            .filter(|s| matches!(s, ApplyStep::Sub(_)))
            .count();
        out.push(format!("CorrelatedApply subs={sub_count}"));
        out.nest(|o| {
            if let Some(input) = &self.input {
                input.explain(env, storage, None, o)?;
            }
            explain_steps(&self.steps, env, storage, o)
        })
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut memo: Vec<FoldMap<Vec<Value>, Memo>> =
            vec![FoldMap::with_seed(env.rc.hash_seed()); self.steps.len()];
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let Some(input) = &self.input else {
            // FROM-less query (1 synthetic empty row): evaluate guarded/volatile subqueries lazily
            // and charge the emitted row through MeteredBatchBuilder so oversized scalar/array
            // subquery results cannot bypass QueryMemoryPool.
            let out_types: Vec<DataType> = self.steps.iter().map(ApplyStep::data_type).collect();
            let mut builder = crate::spill::MeteredBatchBuilder::new(&out_types, env.rc);
            let mut row: Vec<Value> = Vec::with_capacity(self.steps.len());
            for (s, memo) in self.steps.iter().zip(memo.iter_mut()) {
                env.rc.check_cancel()?;
                let v = s.eval_row(memo, &row, env.clone(), storage, &mut held)?;
                row.push(v);
            }
            push_first_metered_row(&mut builder, &row)?;
            return Ok(Box::new(builder.finish().into_iter().map(Ok)));
        };
        let mut input = input.run(env.clone(), storage)?;
        let mut cur_batch: Option<ResultBatch> = None;
        let mut cur_idx = 0usize;
        let mut out_types: Option<Vec<DataType>> = None;
        let mut pending_row: Option<Vec<Value>> = None;
        let mut row: Vec<Value> = Vec::new();
        let mut done = false;
        Ok(Box::new(std::iter::from_fn(move || {
            if done {
                return None;
            }
            let mut builder: Option<crate::spill::MeteredBatchBuilder<'a>> = out_types
                .as_deref()
                .map(|ts| crate::spill::MeteredBatchBuilder::new(ts, env.rc));
            if let Some(pending) = pending_row.take()
                && let Some(b) = builder.as_mut()
                && let Err(e) = push_first_metered_row(b, &pending)
            {
                done = true;
                return Some(Err(e));
            }
            loop {
                if builder
                    .as_ref()
                    .is_some_and(crate::spill::MeteredBatchBuilder::is_full)
                {
                    return builder
                        .take()
                        .and_then(crate::spill::MeteredBatchBuilder::finish)
                        .map(Ok);
                }
                if cur_batch.as_ref().is_none_or(|b| cur_idx >= b.len()) {
                    if builder.as_ref().is_some_and(|b| !b.can_pull_upstream()) {
                        return builder
                            .take()
                            .and_then(crate::spill::MeteredBatchBuilder::finish)
                            .map(Ok);
                    }
                    // Drop the consumed upstream batch before pulling the next one so two live
                    // input batches never overlap in memory.
                    cur_batch = None;
                    match input.next() {
                        Some(Ok(b)) => {
                            if b.is_empty() {
                                continue;
                            }
                            if out_types.is_none() {
                                let ts: Vec<DataType> = b
                                    .columns()
                                    .iter()
                                    .map(Column::data_type)
                                    .chain(self.steps.iter().map(ApplyStep::data_type))
                                    .collect();
                                builder = Some(crate::spill::MeteredBatchBuilder::new(&ts, env.rc));
                                out_types = Some(ts);
                            }
                            cur_batch = Some(b);
                            cur_idx = 0;
                        }
                        Some(Err(e)) => {
                            done = true;
                            return Some(Err(e));
                        }
                        None => {
                            done = true;
                            return builder
                                .take()
                                .and_then(crate::spill::MeteredBatchBuilder::finish)
                                .map(Ok);
                        }
                    }
                }
                if builder
                    .as_ref()
                    .is_some_and(|b| b.len() > 0 && !b.can_pull_upstream())
                {
                    return builder
                        .take()
                        .and_then(crate::spill::MeteredBatchBuilder::finish)
                        .map(Ok);
                }
                evict_memo_if_tight(&mut memo, &mut held, env.rc);
                if let Err(e) = env.rc.check_cancel() {
                    done = true;
                    return Some(Err(e));
                }
                let Some(batch) = cur_batch.as_ref() else {
                    continue;
                };
                row.clear();
                for col in batch.columns() {
                    row.push(col.get(cur_idx));
                }
                cur_idx += 1;
                // Evaluate steps row-by-row left-to-right so volatile steps (`nextval`, `random`)
                // advance in row order while still feeding each step's value into later guards.
                for (s, memo) in self.steps.iter().zip(memo.iter_mut()) {
                    match s.eval_row(memo, &row, env.clone(), storage, &mut held) {
                        Ok(v) => row.push(v),
                        Err(e) => {
                            done = true;
                            return Some(Err(e));
                        }
                    }
                }
                let Some(b) = builder.as_mut() else {
                    continue;
                };
                match b.try_push_row(&row) {
                    Ok(true) => {}
                    Ok(false) => {
                        pending_row = Some(std::mem::take(&mut row));
                        return builder
                            .take()
                            .and_then(crate::spill::MeteredBatchBuilder::finish)
                            .map(Ok);
                    }
                    Err(e) => {
                        done = true;
                        return Some(Err(e));
                    }
                }
            }
        })))
    }
}

impl Correlated {
    fn sub_type(&self) -> DataType {
        match self.sub.kind {
            Kind::Exists(_) | Kind::In(_) | Kind::RowIn(_) => DataType::Bool,
            Kind::Array => DataType::Array(
                rizzdb_core::ArrayElemType::from_data_type(self.sub.column)
                    .unwrap_or(rizzdb_core::ArrayElemType::Text),
            ),
            Kind::Scalar(ExprType::Known(dt)) => dt,
            Kind::Scalar(_) => self.sub.column,
        }
    }

    pub(crate) fn eval_row(
        &self,
        memo: &mut FoldMap<Vec<Value>, Memo>,
        row: &[Value],
        env: Env<'_>,
        storage: &dyn Storage,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        if let Some(g) = &self.guard {
            let taken = crate::expr::eval_row(g, row, &[], &env)?;
            if !crate::expr::expect_bool_condition(taken, "CASE WHEN")? {
                return Ok(Value::Null);
            }
        }
        let key: Vec<Value> = self.outer.iter().map(|&s| row[s].clone()).collect();
        if !self.volatile
            && let Some(m) = memo.get(&key)
        {
            return match m {
                Memo::Value(v) => Ok(v.clone()),
                Memo::In(test) => crate::expr::eval_row(test, row, &[], &env),
            };
        }
        env.rc.check_cancel()?;
        let mut params: Vec<Value> = env.params.to_vec();
        // alloc-bounded: O(schema) query param count (<= Limit::ParamIndex)
        params.resize(self.own_params, Value::Null);
        params.extend(key.iter().cloned());
        let scans = crate::scan_cells(self.sub_scans);
        let inner = Env {
            params: crate::expr::EnvRef::Borrowed(&params),
            scans: crate::expr::EnvRef::Borrowed(&scans),
            ..env.clone()
        };
        let (sub_val, sub_res) = self.sub.value(inner, storage)?;
        let row_set_bytes = sub_res.bytes();
        let m = match (&self.lhs, &self.sub.kind, &sub_val) {
            (
                Some(super::row_in::CorrelatedInLhs::Scalar(lhs)),
                Kind::In(negated),
                super::SubVal::Set(set),
            ) => Memo::In(TypedExpr::in_values_with_seed(
                lhs.clone(),
                set.clone(),
                self.sub.column,
                *negated,
                env.rc.hash_seed(),
            )),
            (
                Some(super::row_in::CorrelatedInLhs::Row(lhs)),
                Kind::RowIn(negated),
                super::SubVal::RowSet(rows),
            ) => Memo::In(TypedExpr::RowInSet {
                exprs: lhs.clone(),
                values: std::sync::Arc::clone(rows),
                negated: *negated,
            }),
            (_, _, super::SubVal::Value(v)) => Memo::Value(v.clone()),
            _ => unreachable!("Correlated::lhs matched SubVal variant"),
        };
        if !self.volatile {
            let key_bytes: usize = key.iter().map(rizzdb_core::query_memory::value_bytes).sum();
            let need = match (&m, &sub_val) {
                (Memo::In(_), super::SubVal::Set(set)) => {
                    let set_bytes: usize =
                        set.iter().map(rizzdb_core::query_memory::value_bytes).sum();
                    key_bytes
                        .saturating_add(set_bytes)
                        .saturating_mul(2)
                        .saturating_add(64)
                        .saturating_add(64usize.saturating_mul(set.len()))
                }
                (Memo::In(_), super::SubVal::RowSet(_)) => {
                    key_bytes.saturating_add(row_set_bytes).saturating_add(64)
                }
                (Memo::Value(v), _) => key_bytes
                    .saturating_add(rizzdb_core::query_memory::value_bytes(v))
                    .saturating_add(64),
                _ => key_bytes.saturating_add(64),
            };
            drop(sub_res);
            let memo_headroom = need
                .saturating_mul(2)
                .saturating_add(env.rc.scan_batch_headroom());
            if env
                .rc
                .remaining_bytes()
                .is_none_or(|rem| rem > memo_headroom)
                && held.try_grow(need)?
            {
                memo.insert(key, m.clone());
            }
        }
        match m {
            Memo::Value(v) => Ok(v),
            Memo::In(test) => crate::expr::eval_row(&test, row, &[], &env),
        }
    }
}

/// A `LEFT JOIN` whose `ON` clause contains one or more correlated subqueries reading left, right,
/// or both sides of the join.
#[derive(Clone, Debug)]
pub(crate) struct CorrelatedLeftJoin {
    left: Box<Statement>,
    right: Box<Statement>,
    plain_on: Vec<TypedExpr>,
    corr_on: Vec<TypedExpr>,
    steps: Vec<ApplyStep>,
    types: Vec<DataType>,
    left_width: usize,
    right_width: usize,
}

/// Whether `s` is a bare `LEFT JOIN` prefix whose final join has a correlated `ON` clause and
/// projects all `FROM`+`JOIN` slots in positional order.
pub(crate) fn left_join_apply_shaped(s: &BoundSelect) -> bool {
    let Some((last, earlier)) = s.joins.split_last() else {
        return false;
    };
    if last.kind != JoinKind::Left
        // scope: planner bail-out, not a scoping rule (SQL forbids NATURAL/USING JOIN with ON).
        || last.natural
        || !last.using.is_empty()
        || !last.on.as_ref().is_some_and(needs_apply_eval)
        || earlier
            .iter()
            .any(|j| j.on.as_ref().is_some_and(needs_apply_eval))
        || s.filter.is_some()
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.fetch_with_ties
        || s.distinct
        || !s.distinct_on.is_empty()
        || !s.unions.is_empty()
    {
        return false;
    }
    let Some(width) = crate::decorrelate::slot_types(s).map(|t| t.len()) else {
        return false;
    };
    s.projections.len() == width
        && s.projections
            .iter()
            .enumerate()
            .all(|(i, p)| matches!(&p.expr, TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == i))
}

pub(super) fn identity_projections(
    types: &[DataType],
) -> (Vec<BoundProjection>, Vec<(String, DataType)>) {
    let projections: Vec<BoundProjection> = types
        .iter()
        .enumerate()
        .map(|(i, &data_type)| BoundProjection {
            name: format!("c{i}"),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type,
            }),
            data_type,
        })
        .collect();
    let cols: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    (projections, cols)
}

pub(crate) fn left_join_apply_of(s: &BoundSelect) -> Option<CorrelatedLeftJoin> {
    if !left_join_apply_shaped(s) {
        return None;
    }
    let mut left_select = s.clone();
    let last = left_select.joins.pop()?;
    left_select.rebuild_input_scope_from_relations();
    let left_types = crate::decorrelate::slot_types(&left_select)?;
    let left_width = left_types.len();
    let (left_proj, left_cols) = identity_projections(&left_types);
    left_select.projections = left_proj;
    left_select.output_schema = left_cols.clone();
    let left = Box::new(plan(&left_select, &left_cols)?);

    let mut right_select = left_select.clone();
    right_select.from = Some(last.right);
    right_select.joins.clear();
    right_select.rebuild_input_scope_from_relations();
    right_select.locking.clear();
    right_select.outer_refs.clear();
    let right_types = crate::decorrelate::slot_types(&right_select)?;
    let right_width = right_types.len();
    let (right_proj, right_cols) = identity_projections(&right_types);
    right_select.projections = right_proj;
    right_select.output_schema = right_cols.clone();
    let right = Box::new(plan(&right_select, &right_cols)?);

    let total_width = left_width + right_width;
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(last.on?, &mut parts);
    // Keep only leading pure (subquery-free) conjuncts in `plain_on`; once any subquery or
    // apply-evaluated conjunct appears, recombine the tail with `AND` so `pull_correlated_guarded`
    // preserves exact short-circuit order (with `implicit_guard = !plain_on.is_empty()` since
    // `CorrelatedLeftJoin` evaluates `plain_on` before `steps`).
    let mut plain_on = Vec::new();
    let mut tail = Vec::new();
    let mut in_tail = false;
    for c in parts {
        if !in_tail && !needs_apply_eval(&c) && !crate::decorrelate::has_subquery(&c) {
            plain_on.push(c);
        } else {
            in_tail = true;
            tail.push(c);
        }
    }
    let mut pulled: Vec<(TypedExpr, DataType)> = Vec::new();
    let mut ok = true;
    let implicit_guard = !plain_on.is_empty();
    let mut corr_on = Vec::new();
    if let Some(mut rem) = tail
        .into_iter()
        .reduce(|a, b| TypedExpr::And(Box::new(a), Box::new(b)))
    {
        pull_correlated_guarded(&mut rem, total_width, &mut pulled, implicit_guard, &mut ok);
        corr_on.push(rem);
    }
    if !ok || pulled.is_empty() {
        return None;
    }
    let steps = pulled_to_steps(&pulled, implicit_guard, false)?;
    let mut types = left_types;
    types.extend(right_types);
    Some(CorrelatedLeftJoin {
        left,
        right,
        plain_on,
        corr_on,
        steps,
        types,
        left_width,
        right_width,
    })
}

impl CorrelatedLeftJoin {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.left.calls(names)
            || self.right.calls(names)
            || self.steps.iter().any(|s| s.calls(names))
            || self
                .plain_on
                .iter()
                .chain(&self.corr_on)
                .any(|e| select::calls_expr(e, names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.left.number_scans(next);
        self.right.number_scans(next);
        for s in &mut self.steps {
            s.number_scans(next);
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.left.limit_without_order() || self.right.limit_without_order()
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        Box::new(
            self.left
                .tables()
                .chain(self.right.tables())
                .chain(self.steps.iter().flat_map(ApplyStep::tables)),
        )
    }

    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let sub_count = self
            .steps
            .iter()
            .filter(|s| matches!(s, ApplyStep::Sub(_)))
            .count();
        out.push(format!("CorrelatedLeftJoin subs={sub_count}"));
        out.nest(|o| {
            self.left.explain(env, storage, None, o)?;
            self.right.explain(env, storage, None, o)?;
            explain_steps(&self.steps, env, storage, o)
        })
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let rc = env.rc;
        let mut right_builder = super::cte_spool::CteSpoolBuilder::new(rc, storage);
        for b in self.right.run(env.clone(), storage)? {
            rc.check_cancel()?;
            right_builder.push(&b?)?;
        }
        let (right_spool, right_held) = right_builder.finish_spool()?;
        let left_iter = self.left.run(env.clone(), storage)?;
        let spec = NestedJoinSpec {
            plain_on: &self.plain_on,
            steps: &self.steps,
            corr_on: &self.corr_on,
            types: &self.types,
            out_width: self.left_width + self.right_width,
            emit_unmatched_left: true,
        };
        Ok(Box::new(MeteredNestedJoinIter::new(
            spec,
            env,
            storage,
            left_iter,
            move |_, _| {
                let _keep_right = &right_held;
                std::sync::Arc::clone(&right_spool).scan(rc)
            },
        )))
    }
}

pub(super) struct NestedJoinSpec<'a> {
    pub(super) plain_on: &'a [TypedExpr],
    pub(super) steps: &'a [ApplyStep],
    pub(super) corr_on: &'a [TypedExpr],
    pub(super) types: &'a [DataType],
    pub(super) out_width: usize,
    pub(super) emit_unmatched_left: bool,
}

enum JoinPull {
    Ready,
    Continue,
    Flush,
    Done,
}

/// Shared metered streaming nested-loop join iterator used by both [`CorrelatedLeftJoin`] and
/// [`super::LateralJoin`].
pub(super) struct MeteredNestedJoinIter<'a, F> {
    spec: NestedJoinSpec<'a>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    left_iter: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    open_right: F,
    on_memo: Vec<FoldMap<Vec<Value>, Memo>>,
    on_held: rizzdb_core::ctx::Reservation<'a>,
    cur_batch: Option<ResultBatch>,
    left_idx: usize,
    right_iter: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
    right_batch: Option<ResultBatch>,
    right_idx: usize,
    matched: bool,
    pending_row: Option<Vec<Value>>,
    combined: Vec<Value>,
    done: bool,
}

impl<'a, F> MeteredNestedJoinIter<'a, F>
where
    F: FnMut(&[Column], usize) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> + 'a,
{
    pub(super) fn new(
        spec: NestedJoinSpec<'a>,
        env: Env<'a>,
        storage: &'a dyn Storage,
        left_iter: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        open_right: F,
    ) -> Self {
        let rc = env.rc;
        let on_memo = vec![FoldMap::with_seed(rc.hash_seed()); spec.steps.len()];
        let cap = (spec.out_width + spec.steps.len()).min(4096);
        Self {
            spec,
            env,
            storage,
            left_iter,
            open_right,
            on_memo,
            on_held: rizzdb_core::ctx::Reservation::new(rc),
            cur_batch: None,
            left_idx: 0,
            right_iter: None,
            right_batch: None,
            right_idx: 0,
            matched: false,
            pending_row: None,
            combined: Vec::with_capacity(cap),
            done: false,
        }
    }

    fn ensure_left(&mut self, builder: &crate::spill::MeteredBatchBuilder<'_>) -> Result<JoinPull> {
        if self
            .cur_batch
            .as_ref()
            .is_some_and(|b| self.left_idx < b.len())
        {
            return Ok(JoinPull::Ready);
        }
        if !builder.can_pull_upstream() {
            return Ok(JoinPull::Flush);
        }
        self.cur_batch = None;
        match self.left_iter.next().transpose()? {
            Some(b) => {
                self.cur_batch = Some(b);
                self.left_idx = 0;
                self.reset_right();
                Ok(JoinPull::Continue)
            }
            None => Ok(JoinPull::Done),
        }
    }

    fn reset_right(&mut self) {
        self.right_iter = None;
        self.right_batch = None;
        self.right_idx = 0;
        self.matched = false;
    }

    fn ensure_right(
        &mut self,
        builder: &mut crate::spill::MeteredBatchBuilder<'_>,
    ) -> Result<JoinPull> {
        if self.right_iter.is_none() {
            if builder.len() > 0 && !builder.can_pull_upstream() {
                return Ok(JoinPull::Flush);
            }
            self.env.rc.check_cancel()?;
            let Some(batch) = self.cur_batch.as_ref() else {
                return Ok(JoinPull::Continue);
            };
            self.right_iter = Some((self.open_right)(batch.columns(), self.left_idx)?);
            self.right_batch = None;
            self.right_idx = 0;
        }
        if self
            .right_batch
            .as_ref()
            .is_some_and(|rb| self.right_idx < rb.len())
        {
            return Ok(JoinPull::Ready);
        }
        match self
            .right_iter
            .as_mut()
            .and_then(Iterator::next)
            .transpose()?
        {
            Some(rb) if !rb.is_empty() => {
                self.right_batch = Some(rb);
                self.right_idx = 0;
                Ok(JoinPull::Ready)
            }
            Some(_) => Ok(JoinPull::Continue),
            None => self.finish_left_row(builder),
        }
    }

    fn finish_left_row(
        &mut self,
        builder: &mut crate::spill::MeteredBatchBuilder<'_>,
    ) -> Result<JoinPull> {
        let unmatched = (!self.matched && self.spec.emit_unmatched_left).then(|| {
            self.cur_batch
                .as_ref()
                .map(|b| build_unmatched_left_row(b.columns(), self.left_idx, self.spec.out_width))
        });
        self.left_idx += 1;
        self.reset_right();
        if let Some(Some(row)) = unmatched
            && !builder.try_push_row(&row)?
        {
            self.pending_row = Some(row);
            return Ok(JoinPull::Flush);
        }
        Ok(JoinPull::Continue)
    }

    fn probe_one(&mut self, builder: &mut crate::spill::MeteredBatchBuilder<'_>) -> Result<bool> {
        let (Some(lbatch), Some(rbatch)) = (self.cur_batch.as_ref(), self.right_batch.as_ref())
        else {
            return Ok(false);
        };
        let lcols = lbatch.columns();
        let rcols = rbatch.columns();
        let r_idx = self.right_idx;
        self.right_idx += 1;
        self.combined.clear();
        for lc in lcols {
            self.combined.push(lc.get(self.left_idx));
        }
        for rc in rcols {
            self.combined.push(rc.get(r_idx));
        }
        if !eval_join_on_row(
            self.spec.plain_on,
            self.spec.steps,
            self.spec.corr_on,
            &mut self.combined,
            &mut self.on_memo,
            &mut self.on_held,
            self.env.clone(),
            self.storage,
        )? {
            return Ok(false);
        }
        self.matched = true;
        let out_slice = &self.combined[..self.spec.out_width];
        if !builder.try_push_row(out_slice)? {
            self.pending_row = Some(out_slice.to_vec());
            return Ok(true);
        }
        Ok(false)
    }

    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        let mut builder = crate::spill::MeteredBatchBuilder::new(self.spec.types, self.env.rc);
        if let Some(pending) = self.pending_row.take() {
            push_first_metered_row(&mut builder, &pending)?;
        }
        let mut probes = 0usize;
        while !builder.is_full() {
            match self.ensure_left(&builder)? {
                JoinPull::Ready => {}
                JoinPull::Continue => continue,
                JoinPull::Flush => return Ok(builder.finish()),
                JoinPull::Done => {
                    self.done = true;
                    return Ok(builder.finish());
                }
            }
            match self.ensure_right(&mut builder)? {
                JoinPull::Ready => {}
                JoinPull::Continue => continue,
                JoinPull::Flush => return Ok(builder.finish()),
                JoinPull::Done => break,
            }
            if builder.len() > 0 && !builder.can_pull_upstream() {
                return Ok(builder.finish());
            }
            evict_memo_if_tight(&mut self.on_memo, &mut self.on_held, self.env.rc);
            probes += 1;
            if probes.is_multiple_of(64) {
                self.env.rc.check_cancel()?;
            }
            if self.probe_one(&mut builder)? {
                return Ok(builder.finish());
            }
        }
        Ok(builder.finish())
    }
}

impl<'a, F> Iterator for MeteredNestedJoinIter<'a, F>
where
    F: FnMut(&[Column], usize) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> + 'a,
{
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_batch() {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_join_on_row(
    plain_on: &[TypedExpr],
    steps: &[ApplyStep],
    corr_on: &[TypedExpr],
    combined: &mut Vec<Value>,
    memo: &mut [FoldMap<Vec<Value>, Memo>],
    held: &mut rizzdb_core::ctx::Reservation<'_>,
    env: Env<'_>,
    storage: &dyn Storage,
) -> Result<bool> {
    if !eval_join_on_preds(plain_on, combined, &env)? {
        return Ok(false);
    }
    for (s, m) in steps.iter().zip(memo.iter_mut()) {
        let v = s.eval_row(m, combined, env.clone(), storage, held)?;
        combined.push(v);
    }
    eval_join_on_preds(corr_on, combined, &env)
}

pub(super) fn evict_memo_if_tight(
    memo: &mut [FoldMap<Vec<Value>, Memo>],
    held: &mut rizzdb_core::ctx::Reservation<'_>,
    rc: &dyn rizzdb_core::ctx::Resources,
) {
    if held.bytes() > 0
        && rc
            .remaining_bytes()
            .is_some_and(|rem| rem < rc.scan_batch_headroom().saturating_add(8192))
    {
        for m in memo {
            m.clear();
        }
        held.clear();
    }
}

pub(super) fn push_first_metered_row(
    builder: &mut crate::spill::MeteredBatchBuilder<'_>,
    row: &[Value],
) -> Result<()> {
    let ok = builder.try_push_row(row)?;
    debug_assert!(
        ok,
        "first row in empty MeteredBatchBuilder must reserve or error"
    );
    Ok(())
}

pub(super) fn build_unmatched_left_row(
    lcols: &[Column],
    left_idx: usize,
    width: usize,
) -> Vec<Value> {
    let mut r = Vec::with_capacity(width.min(4096));
    for lc in lcols {
        r.push(lc.get(left_idx));
    }
    // alloc-bounded: O(schema) joined row width (<= Limit::Columns)
    r.resize(width, Value::Null);
    r
}

pub(super) fn eval_join_on_preds(
    preds: &[TypedExpr],
    combined: &[Value],
    env: &Env<'_>,
) -> Result<bool> {
    for p in preds {
        let v = crate::expr::eval_row(p, combined, &[], env)?;
        if !crate::expr::expect_bool_condition(v, "JOIN ON")? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A planned multi-column sub-SELECT (`UPDATE ... SET (c1, c2) = (SELECT ...)`), supporting both
/// uncorrelated and correlated references to the target (or joined `FROM`) row via the same
/// outer-column-to-parameter rewrite used by [`Correlated`].
#[derive(Clone, Debug)]
pub(crate) struct CorrelatedMultiSub {
    plan: Box<Statement>,
    sub_scans: usize,
    outer: Vec<usize>,
    own_params: usize,
    arity: usize,
}

impl CorrelatedMultiSub {
    pub(crate) fn plan(body: &BoundSelect) -> Option<Self> {
        let mut rewritten = body.clone();
        let own_params = max_param(&rewritten);
        let mut outer = Vec::new();
        let mut ok = true;
        bind_outer(&mut rewritten, 0, own_params, &mut outer, &mut ok);
        if !ok {
            return None;
        }
        let columns = rewritten.output_schema.clone();
        let arity = columns.len();
        let mut sub_plan = if super::plain(&rewritten) {
            plan(&rewritten, &columns)?
        } else {
            plan(&super::inline_ctes(&rewritten)?, &columns)?
        };
        let mut sub_scans = 0;
        sub_plan.number_scans(&mut sub_scans);
        Some(Self {
            plan: Box::new(sub_plan),
            sub_scans,
            outer,
            own_params,
            arity,
        })
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.plan.calls(names)
    }

    pub(crate) fn number_scans(&mut self, _next: &mut usize) {
        let mut n = 0;
        self.plan.number_scans(&mut n);
        self.sub_scans = n;
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        self.plan.tables()
    }

    /// Evaluates the multi-column sub-SELECT for one outer row:
    /// - 0 rows -> `vec![Value::Null; arity]`
    /// - 1 row  -> its column values
    /// - >1 row -> SQLSTATE `21000` (`Error::CardinalityViolation`)
    pub(crate) fn eval_single_row(
        &self,
        outer_row: &[Value],
        env: Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Vec<Value>> {
        env.rc.check_cancel()?;
        let mut params: Vec<Value> = env.params.to_vec();
        // alloc-bounded: O(schema) query param count + outer column refs
        params.resize(self.own_params, Value::Null);
        for &slot in &self.outer {
            params.push(outer_row[slot].clone());
        }
        let scans = crate::scan_cells(self.sub_scans);
        let inner = Env {
            params: crate::expr::EnvRef::Borrowed(&params),
            scans: crate::expr::EnvRef::Borrowed(&scans),
            ..env
        };
        let mut out: Option<Vec<Value>> = None;
        self.plan.for_each(inner, storage, &mut |b| {
            if b.is_empty() {
                return Ok(true);
            }
            if b.len() > 1 || out.is_some() {
                return Err(rizzdb_core::Error::CardinalityViolation {
                    message: "more than one row returned by a subquery used as an expression"
                        .into(),
                });
            }
            out = Some(b.columns().iter().map(|c| c.get(0)).collect());
            Ok(true)
        })?;
        // alloc-bounded: O(schema) multi-column SET arity (<= Limit::Columns)
        Ok(out.unwrap_or_else(|| vec![Value::Null; self.arity]))
    }
}
