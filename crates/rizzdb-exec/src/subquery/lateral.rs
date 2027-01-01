//! Unified `LATERAL` join operator (`INNER`/`CROSS`/`LEFT`) for correlated derived subqueries
//! and correlated `FROM` table-valued functions (including `WITH ORDINALITY`).
//!
//! Uncorrelated `LATERAL` items have `BoundJoin::lateral == false` and stay on standard join
//! plans (`ADR-0079`). Correlated lateral joins execute left-to-right via [`LateralJoin`],
//! reusing `apply`'s outer-slot parameter remapping for subqueries and [`TableFunc::run_for_row`]
//! for table functions.

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{Column, DataType, FoldMap, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BindScope, BoundFrom, BoundSelect, ColumnBinding, JoinKind, ScopeId, SlotId, TypeCoercer,
    TypedExpr,
};

use crate::expr::{Env, EnvRef};
use crate::select;
use crate::spill::MeteredBatchBuilder;
use crate::storage::Storage;

use super::apply::{
    ApplyStep, Memo, MeteredNestedJoinIter, NestedJoinSpec, bind_outer, build_unmatched_left_row,
    eval_join_on_row, evict_memo_if_tight, explain_inner_params, explain_steps,
    identity_projections, max_param, pulled_to_steps, push_first_metered_row,
};
use super::table_func::{TableFunc, table_func_correlated};
use super::{Statement, plan};

/// A correlated `INNER`/`CROSS` or `LEFT` lateral join whose right-hand side is either a
/// correlated derived subquery or a correlated `FROM` table-valued function.
#[derive(Clone, Debug)]
pub(crate) struct LateralJoin {
    kind: JoinKind,
    left: Box<Statement>,
    right: LateralRight,
    plain_on: Vec<TypedExpr>,
    corr_on: Vec<TypedExpr>,
    on_steps: Vec<ApplyStep>,
    types: Vec<DataType>,
    left_width: usize,
    right_width: usize,
}

#[derive(Clone, Debug)]
enum LateralRight {
    Subquery {
        plan: Box<Statement>,
        outer: Vec<usize>,
        own_params: usize,
        sub_scans: usize,
    },
    TableFunc {
        func: TableFunc,
        arg_steps: Vec<ApplyStep>,
    },
}

/// Whether `s` contains any correlated lateral join.
pub(crate) fn has_lateral_join(s: &BoundSelect) -> bool {
    s.joins.iter().any(|j| j.lateral)
}

/// Whether `s` is a bare join prefix whose final join is the sole lateral join and whose
/// projections emit all `FROM`+`JOIN` slots in positional order.
pub(crate) fn lateral_join_shaped(s: &BoundSelect) -> bool {
    let Some((last, earlier)) = s.joins.split_last() else {
        return false;
    };
    if !last.lateral
        || !matches!(last.kind, JoinKind::Inner | JoinKind::Left)
        || earlier.iter().any(|j| j.lateral)
        || !s.ctes.is_empty()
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
        || !s.locking.is_empty()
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

/// Isolates `FROM` + `joins[0..=lat_idx]` (up to the earliest lateral join) into a `\0latjoin`
/// derived table exposing identical positional slots `0..prefix_width`.
pub(crate) fn split_lateral_join(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    let lat_idx = s.joins.iter().position(|j| j.lateral)?;
    if !matches!(s.joins[lat_idx].kind, JoinKind::Inner | JoinKind::Left) {
        return None;
    }
    let mut s0 = s.clone();
    s0.joins.truncate(lat_idx + 1);
    s0.ctes.clear();
    s0.filter = None;
    s0.group_by.clear();
    s0.having = None;
    s0.order_by.clear();
    s0.limit = None;
    s0.offset = None;
    s0.limit_expr = None;
    s0.offset_expr = None;
    s0.fetch_with_ties = false;
    s0.distinct = false;
    s0.distinct_on.clear();
    s0.wildcard = false;
    s0.unions.clear();
    s0.locking.clear();
    s0.rebuild_input_scope_from_relations();
    let prefix_types = crate::decorrelate::slot_types(&s0)?;
    let (projections, derived_columns) = identity_projections(&prefix_types);
    s0.projections = projections;
    s0.output_schema = derived_columns.clone();
    let mut trailing = s.joins[lat_idx + 1..].to_vec();
    if trailing
        .iter()
        // scope: checks whether trailing joins need NATURAL/USING lowering before wrapping prefix.
        .any(|j| j.natural || !j.using.is_empty())
    {
        lower_trailing_natural_using(&s0, &mut trailing)?;
    }
    let mut s1 = s.clone();
    s1.replace_from_prefix(s0, "\u{0}latjoin", derived_columns, trailing);
    debug_assert!(
        s1.verify_invariants().is_ok(),
        "split_lateral_join violated BoundSelect invariants: {:?}",
        s1.verify_invariants()
    );
    Some((s1, columns.to_vec()))
}

/// Materializes `NATURAL`/`USING` join predicates on trailing joins using the true pre-split
/// [`BindScope`] (including `FULL JOIN ... USING` `coalesce_with` merges and `RIGHT JOIN`
/// shadowing, `docs/internals/sql-and-types.md`) before the prefix is wrapped into `\0latjoin`.
fn lower_trailing_natural_using(
    s0: &BoundSelect,
    trailing: &mut [rizzdb_sql::BoundJoin],
) -> Option<()> {
    let mut ns = replay_scope(s0)?;
    for j in trailing {
        let cols = j.right.output_columns()?;
        let joined = ns
            .push_join(
                Some(j.right.qualifier().to_owned()),
                cols.clone(),
                j.natural,
                &j.using,
            )
            .ok()?;
        if !joined.natural_pairs.is_empty() {
            let mut preds = Vec::with_capacity(joined.natural_pairs.len() + 1);
            append_natural_using_eq(
                &ns,
                &joined.natural_pairs,
                &cols,
                joined.slots.start,
                &mut preds,
            );
            if let Some(existing) = j.on.take() {
                preds.push(existing);
            }
            j.on = rizzdb_sql::combine_typed_conjuncts(preds);
        }
        j.natural = false; // scope: materialized via BindScope::push_join above (docs/internals/sql-and-types.md).
        j.using.clear();
        ns.close_join(j.kind, &joined);
    }
    Some(())
}

fn replay_scope(s: &BoundSelect) -> Option<BindScope> {
    let first = s.from.as_ref()?;
    let mut ns = BindScope::new(ScopeId(0));
    ns.push_item(Some(first.qualifier().to_owned()), first.output_columns()?)
        .ok()?;
    for j in &s.joins {
        let cols = j.right.output_columns()?;
        let joined = ns
            .push_join(
                Some(j.right.qualifier().to_owned()),
                cols,
                j.natural,
                &j.using,
            )
            .ok()?;
        ns.close_join(j.kind, &joined);
    }
    Some(ns)
}

/// Plans a [`lateral_join_shaped`] query into a [`LateralJoin`] operator.
pub(crate) fn lateral_join_of(s: &BoundSelect) -> Option<LateralJoin> {
    if !lateral_join_shaped(s) {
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

    let right_cols = last.right.output_columns()?;
    let right_types: Vec<DataType> = right_cols.iter().map(|c| c.1).collect();
    let right_width = right_types.len();

    let mut plain_on = Vec::new();
    // scope: delegates NATURAL/USING predicate synthesis to BindScope::push_join (docs/internals/sql-and-types.md).
    if last.natural || !last.using.is_empty() {
        append_natural_using_preds(
            &left_select,
            last.right.qualifier(),
            &right_cols,
            left_width,
            last.natural, // scope: forwarded verbatim to BindScope::push_join
            &last.using,
            &mut plain_on,
        )?;
    }

    let right = build_lateral_right(last.right, left_width)?;
    let (on_steps, corr_on) = split_lateral_on(last.on, left_width + right_width, &mut plain_on)?;
    let mut types = left_types;
    types.extend(right_types);
    Some(LateralJoin {
        kind: last.kind,
        left,
        right,
        plain_on,
        corr_on,
        on_steps,
        types,
        left_width,
        right_width,
    })
}

fn append_natural_using_eq(
    ns: &BindScope,
    pairs: &[(usize, usize)],
    right_cols: &[(String, DataType)],
    left_width: usize,
    out: &mut Vec<TypedExpr>,
) {
    for &(l, r) in pairs {
        let lhs = ns.entries[l].to_expr(0);
        let rhs = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(r),
            depth: 0,
            data_type: right_cols[r - left_width].1,
        });
        out.push(TypeCoercer::coerce_expr(TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }));
    }
}

fn append_natural_using_preds(
    left_select: &BoundSelect,
    right_qualifier: &str,
    right_cols: &[(String, DataType)],
    left_width: usize,
    natural: bool,
    using: &[String],
    plain_on: &mut Vec<TypedExpr>,
) -> Option<()> {
    let mut ns = replay_scope(left_select)?;
    let joined = ns
        .push_join(
            Some(right_qualifier.to_owned()),
            right_cols.to_vec(),
            natural,
            using,
        )
        .ok()?;
    append_natural_using_eq(&ns, &joined.natural_pairs, right_cols, left_width, plain_on);
    Some(())
}

fn build_lateral_right(right: BoundFrom, left_width: usize) -> Option<LateralRight> {
    match right {
        BoundFrom::Subquery { mut query, .. } => {
            let own_params = max_param(&query);
            let mut outer = Vec::new();
            let mut ok = true;
            bind_outer(&mut query, 0, own_params, &mut outer, &mut ok);
            if !ok {
                return None;
            }
            super::flatten_derived(&mut query);
            crate::decorrelate::decorrelate(&mut query);
            let body_cols: Vec<(String, DataType)> = query
                .projections
                .iter()
                .map(|p| (p.name.clone(), p.data_type))
                .collect();
            let mut sub_plan = plan(&query, &body_cols)?;
            let mut sub_scans = 0;
            sub_plan.number_scans(&mut sub_scans);
            Some(LateralRight::Subquery {
                plan: Box::new(sub_plan),
                outer,
                own_params,
                sub_scans,
            })
        }
        BoundFrom::TableFunc {
            name,
            mut args,
            qualifier,
            columns,
            with_ordinality,
        } => {
            let mut pulled = Vec::new();
            let mut ok = true;
            for a in &mut args {
                super::split::pull_all_guarded(a, left_width, &mut pulled, &mut ok);
            }
            if !ok {
                return None;
            }
            let arg_steps = if pulled.is_empty() {
                Vec::new()
            } else {
                pulled_to_steps(&pulled, true, false)?
            };
            let rewritten = BoundFrom::TableFunc {
                name,
                args,
                qualifier,
                columns,
                with_ordinality,
            };
            let func = table_func_correlated(&rewritten)?;
            Some(LateralRight::TableFunc { func, arg_steps })
        }
        _ => None,
    }
}

fn split_lateral_on(
    on: Option<TypedExpr>,
    total_width: usize,
    plain_on: &mut Vec<TypedExpr>,
) -> Option<(Vec<ApplyStep>, Vec<TypedExpr>)> {
    let Some(on_expr) = on else {
        return Some((Vec::new(), Vec::new()));
    };
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(on_expr, &mut parts);
    let mut tail = Vec::new();
    let mut in_tail = false;
    for c in parts {
        if !in_tail && !crate::decorrelate::has_subquery(&c) {
            plain_on.push(c);
        } else {
            in_tail = true;
            tail.push(c);
        }
    }
    let Some(mut rem) = tail
        .into_iter()
        .reduce(|a, b| TypedExpr::And(Box::new(a), Box::new(b)))
    else {
        return Some((Vec::new(), Vec::new()));
    };
    let mut pulled = Vec::new();
    let mut ok = true;
    super::split::pull_all_guarded(&mut rem, total_width, &mut pulled, &mut ok);
    if !ok {
        return None;
    }
    let steps = pulled_to_steps(&pulled, true, false)?;
    Some((steps, vec![rem]))
}

impl LateralRight {
    fn arg_steps_len(&self) -> usize {
        match self {
            Self::Subquery { .. } => 0,
            Self::TableFunc { arg_steps, .. } => arg_steps.len(),
        }
    }

    fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Subquery { plan, .. } => plan.calls(names),
            Self::TableFunc { func, arg_steps } => {
                names.iter().any(|n| func.name.eq_ignore_ascii_case(n))
                    || func.args.iter().any(|a| select::calls_expr(a, names))
                    || arg_steps.iter().any(|s| s.calls(names))
            }
        }
    }

    fn number_scans(&mut self, next: &mut usize) {
        match self {
            Self::Subquery {
                plan, sub_scans, ..
            } => {
                let mut n = 0;
                plan.number_scans(&mut n);
                *sub_scans = n;
            }
            Self::TableFunc { arg_steps, .. } => {
                for s in arg_steps {
                    s.number_scans(next);
                }
            }
        }
    }

    fn limit_without_order(&self) -> bool {
        match self {
            Self::Subquery { plan, .. } => plan.limit_without_order(),
            Self::TableFunc { .. } => false,
        }
    }

    fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Subquery { plan, .. } => plan.tables(),
            Self::TableFunc { arg_steps, .. } => {
                Box::new(arg_steps.iter().flat_map(ApplyStep::tables))
            }
        }
    }

    fn for_each_row<'a>(
        &'a self,
        left_row: &[Value],
        arg_memo: &mut [FoldMap<Vec<Value>, Memo>],
        held: &mut rizzdb_core::ctx::Reservation<'a>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
        on_batch: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Self::Subquery {
                plan,
                outer,
                own_params,
                sub_scans,
            } => {
                let params = build_inner_params(&env.params, *own_params, outer, left_row);
                let scans = crate::scan_cells(*sub_scans);
                let inner_env = Env {
                    params: EnvRef::Borrowed(&params),
                    scans: EnvRef::Borrowed(&scans),
                    ..env.clone()
                };
                plan.for_each(inner_env, storage, on_batch)
            }
            Self::TableFunc { func, arg_steps } => {
                let eval_row =
                    eval_table_func_row(left_row, arg_steps, arg_memo, held, env, storage)?;
                for rb in func.run_for_row(&eval_row, env.clone())? {
                    if !on_batch(rb?)? {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    fn open_iter<'a>(
        &'a self,
        left_row: &[Value],
        arg_memo: &mut [FoldMap<Vec<Value>, Memo>],
        held: &mut rizzdb_core::ctx::Reservation<'a>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        match self {
            Self::Subquery {
                plan,
                outer,
                own_params,
                sub_scans,
            } => {
                let params = build_inner_params(&env.params, *own_params, outer, left_row);
                let scans = crate::scan_cells(*sub_scans);
                let inner_env = Env {
                    params: EnvRef::Shared(std::rc::Rc::from(params)),
                    scans: EnvRef::Shared(std::rc::Rc::from(scans)),
                    ..env.clone()
                };
                plan.run(inner_env, storage)
            }
            Self::TableFunc { func, arg_steps } => {
                let eval_row =
                    eval_table_func_row(left_row, arg_steps, arg_memo, held, env, storage)?;
                func.run_for_row(&eval_row, env.clone())
            }
        }
    }
}

fn build_inner_params(
    outer_params: &[Value],
    own_params: usize,
    outer_slots: &[usize],
    left_row: &[Value],
) -> Vec<Value> {
    let mut params = Vec::with_capacity((own_params + outer_slots.len()).min(4096));
    params.extend_from_slice(outer_params);
    // alloc-bounded: O(schema) query param count (<= Limit::ParamIndex)
    params.resize(own_params, Value::Null);
    for &slot in outer_slots {
        params.push(left_row[slot].clone());
    }
    params
}

fn eval_table_func_row<'a>(
    left_row: &[Value],
    arg_steps: &[ApplyStep],
    arg_memo: &mut [FoldMap<Vec<Value>, Memo>],
    held: &mut rizzdb_core::ctx::Reservation<'a>,
    env: &Env<'a>,
    storage: &'a dyn Storage,
) -> Result<Vec<Value>> {
    let mut eval_row = Vec::with_capacity((left_row.len() + arg_steps.len()).min(4096));
    eval_row.extend_from_slice(left_row);
    for (i, step) in arg_steps.iter().enumerate() {
        evict_memo_if_tight(arg_memo, held, env.rc);
        let v = step.eval_row(&mut arg_memo[i], &eval_row, env.clone(), storage, held)?;
        eval_row.push(v);
    }
    Ok(eval_row)
}

fn extract_row(cols: &[Column], idx: usize, dst: &mut Vec<Value>) {
    dst.clear();
    for c in cols {
        dst.push(c.get(idx));
    }
}

fn emit_metered_row<'a>(
    builder: &mut MeteredBatchBuilder<'a>,
    types: &[DataType],
    row: &[Value],
    rc: &'a dyn rizzdb_core::ctx::Resources,
    emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    stop: &mut bool,
) -> Result<bool> {
    if !builder.try_push_row(row)? {
        let prev = std::mem::replace(builder, MeteredBatchBuilder::new(types, rc));
        if let Some(b) = prev.finish()
            && !emit(b)?
        {
            *stop = true;
            return Ok(false);
        }
        push_first_metered_row(builder, row)?;
    }
    if builder.is_full() {
        let prev = std::mem::replace(builder, MeteredBatchBuilder::new(types, rc));
        if let Some(b) = prev.finish()
            && !emit(b)?
        {
            *stop = true;
            return Ok(false);
        }
    }
    Ok(true)
}

impl LateralJoin {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.left.calls(names)
            || self.right.calls(names)
            || self.on_steps.iter().any(|s| s.calls(names))
            || self
                .plain_on
                .iter()
                .chain(&self.corr_on)
                .any(|e| select::calls_expr(e, names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.left.number_scans(next);
        self.right.number_scans(next);
        for s in &mut self.on_steps {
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
                .chain(self.on_steps.iter().flat_map(ApplyStep::tables)),
        )
    }

    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let mode = if self.kind == JoinKind::Left {
            "LEFT"
        } else {
            "INNER"
        };
        out.push(format!("LateralJoin ({mode})"));
        out.nest(|o| {
            self.left.explain(env, storage, None, o)?;
            match &self.right {
                LateralRight::Subquery {
                    plan,
                    outer,
                    own_params,
                    sub_scans,
                } => {
                    let params = explain_inner_params(&env.params, *own_params, outer.len());
                    let scans = crate::scan_cells(*sub_scans);
                    let inner_env = Env {
                        params: EnvRef::Borrowed(&params),
                        scans: EnvRef::Borrowed(&scans),
                        ..env.clone()
                    };
                    plan.explain(&inner_env, storage, None, o)?;
                }
                LateralRight::TableFunc { func, arg_steps } => {
                    o.push(format!("FunctionScan {}", func.name.to_lowercase()));
                    if !arg_steps.is_empty() {
                        explain_steps(arg_steps, env, storage, o)?;
                    }
                }
            }
            if !self.on_steps.is_empty() {
                explain_steps(&self.on_steps, env, storage, o)?;
            }
            Ok(())
        })
    }

    /// Streams joined rows directly through `emit` with zero per-row spooling and early stop.
    pub(crate) fn for_each<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        let mut state = LateralForEachState {
            builder: MeteredBatchBuilder::new(&self.types, env.rc),
            on_memo: vec![FoldMap::with_seed(env.rc.hash_seed()); self.on_steps.len()],
            // alloc-bounded: O(plan) subquery steps in table-function arguments (<= Limit::ExprDepth)
            arg_memo: vec![FoldMap::with_seed(env.rc.hash_seed()); self.right.arg_steps_len()],
            on_held: rizzdb_core::ctx::Reservation::new(env.rc),
            arg_held: rizzdb_core::ctx::Reservation::new(env.rc),
            left_row: Vec::with_capacity(self.left_width.min(4096)),
            combined: Vec::with_capacity(
                (self.left_width + self.right_width + self.on_steps.len()).min(4096),
            ),
            stop: false,
        };
        self.left.for_each(env.clone(), storage, &mut |lbatch| {
            let lcols = lbatch.columns();
            for left_idx in 0..lbatch.len() {
                if state.stop {
                    return Ok(false);
                }
                self.for_each_left_row(lcols, left_idx, &mut state, &env, storage, emit)?;
            }
            Ok(!state.stop)
        })?;
        if !state.stop
            && let Some(b) = state.builder.finish()
        {
            let _ = emit(b)?;
        }
        Ok(())
    }

    fn for_each_left_row<'a>(
        &'a self,
        lcols: &[Column],
        left_idx: usize,
        state: &mut LateralForEachState<'a>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
        emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        env.rc.check_cancel()?;
        if state.builder.len() > 0 && !state.builder.can_pull_upstream() {
            let prev = std::mem::replace(
                &mut state.builder,
                MeteredBatchBuilder::new(&self.types, env.rc),
            );
            if let Some(b) = prev.finish()
                && !emit(b)?
            {
                state.stop = true;
                return Ok(());
            }
        }
        extract_row(lcols, left_idx, &mut state.left_row);
        let out_width = self.left_width + self.right_width;
        let mut matched = false;
        let mut probes = 0usize;
        let left_row = &state.left_row;
        let on_memo = &mut state.on_memo;
        let on_held = &mut state.on_held;
        let combined = &mut state.combined;
        let builder = &mut state.builder;
        let stop = &mut state.stop;
        self.right.for_each_row(
            left_row,
            &mut state.arg_memo,
            &mut state.arg_held,
            env,
            storage,
            &mut |rbatch| {
                let rcols = rbatch.columns();
                for r_idx in 0..rbatch.len() {
                    probes += 1;
                    if probes.is_multiple_of(64) {
                        env.rc.check_cancel()?;
                    }
                    evict_memo_if_tight(on_memo, on_held, env.rc);
                    combined.clear();
                    combined.extend_from_slice(left_row);
                    for rc in rcols {
                        combined.push(rc.get(r_idx));
                    }
                    if !eval_join_on_row(
                        &self.plain_on,
                        &self.on_steps,
                        &self.corr_on,
                        combined,
                        on_memo,
                        on_held,
                        env.clone(),
                        storage,
                    )? {
                        continue;
                    }
                    matched = true;
                    if !emit_metered_row(
                        builder,
                        &self.types,
                        &combined[..out_width],
                        env.rc,
                        emit,
                        stop,
                    )? {
                        return Ok(false);
                    }
                }
                Ok(true)
            },
        )?;
        if !state.stop && !matched && self.kind == JoinKind::Left {
            let unmatched = build_unmatched_left_row(lcols, left_idx, out_width);
            let _ = emit_metered_row(
                &mut state.builder,
                &self.types,
                &unmatched,
                env.rc,
                emit,
                &mut state.stop,
            )?;
        }
        Ok(())
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let left_iter = self.left.run(env.clone(), storage)?;
        let mut arg_memo: Vec<FoldMap<Vec<Value>, Memo>> =
            // alloc-bounded: O(plan) subquery steps in table-function arguments (<= Limit::ExprDepth)
            vec![FoldMap::with_seed(env.rc.hash_seed()); self.right.arg_steps_len()];
        let mut arg_held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut left_row = Vec::with_capacity(self.left_width.min(4096));
        let spec = NestedJoinSpec {
            plain_on: &self.plain_on,
            steps: &self.on_steps,
            corr_on: &self.corr_on,
            types: &self.types,
            out_width: self.left_width + self.right_width,
            emit_unmatched_left: self.kind == JoinKind::Left,
        };
        let open_env = env.clone();
        Ok(Box::new(MeteredNestedJoinIter::new(
            spec,
            env,
            storage,
            left_iter,
            move |lcols, left_idx| {
                extract_row(lcols, left_idx, &mut left_row);
                self.right
                    .open_iter(&left_row, &mut arg_memo, &mut arg_held, &open_env, storage)
            },
        )))
    }
}

struct LateralForEachState<'a> {
    builder: MeteredBatchBuilder<'a>,
    on_memo: Vec<FoldMap<Vec<Value>, Memo>>,
    arg_memo: Vec<FoldMap<Vec<Value>, Memo>>,
    on_held: rizzdb_core::ctx::Reservation<'a>,
    arg_held: rizzdb_core::ctx::Reservation<'a>,
    left_row: Vec<Value>,
    combined: Vec<Value>,
    stop: bool,
}
