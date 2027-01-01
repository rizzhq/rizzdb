//! Planning logic for functional-dependency and star-schema [`PreAggJoin`] pushdown (`ADR-0079`).

use std::sync::Arc;

use rizzdb_core::ast::{AggFunc, CmpOp};
use rizzdb_core::{CastTarget, ColumnId, DataType, TableDef, TableId};
use rizzdb_sql::{
    AggregatePlan, BindScope, BoundFrom, BoundOrderTarget, BoundSelect, ColumnBinding, PlanAgg,
    ScopeId, SlotId, TypedExpr,
};

use crate::aggregate;
use crate::select::walk;

use super::{DimJoin, PreAggJoin, Stage2Agg, TopNPlan};

struct DimCand<'a> {
    table: TableId,
    def: &'a Arc<TableDef>,
    base: usize,
    width: usize,
    pk_col: ColumnId,
    pk_global: usize,
    pk_dt: DataType,
    live: Vec<ColumnId>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_plan_star(
    s: &BoundSelect,
    ap: &AggregatePlan,
    out_types: &[DataType],
    inputs: &[(&BoundFrom, usize, usize)],
    fact_idx: usize,
    all_conjuncts: &[&TypedExpr],
) -> Option<PreAggJoin> {
    let (fact_from, fact_base, fact_w) = inputs[fact_idx];
    let in_fact = |slot: usize| slot >= fact_base && slot < fact_base + fact_w;

    // Every non-fact input must be a base table with a single-column non-float key PK.
    let mut dim_cands: Vec<DimCand<'_>> = Vec::with_capacity(inputs.len() - 1);
    for (idx, &(from, base, width)) in inputs.iter().enumerate() {
        if idx == fact_idx {
            continue;
        }
        let BoundFrom::Table {
            table_id,
            def,
            emit_row_id: false,
            ..
        } = from
        else {
            return None;
        };
        if def.primary_key.len() != 1 {
            return None;
        }
        let pk_col = def.primary_key[0];
        let live: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        let pk_local = live.iter().position(|c| *c == pk_col)?;
        let pk_dt = def.columns[pk_col.index()].data_type;
        if !pk_dt.is_key_type() || matches!(pk_dt, DataType::Float32 | DataType::Float64) {
            return None;
        }
        dim_cands.push(DimCand {
            table: *table_id,
            def,
            base,
            width,
            pk_col,
            pk_global: base + pk_local,
            pk_dt,
            live,
        });
    }
    let dcount = dim_cands.len();
    let dim_of_slot = |slot: usize| -> Option<usize> {
        dim_cands
            .iter()
            .position(|d| slot >= d.base && slot < d.base + d.width)
    };

    // Partition conjuncts into star equi-joins (`dim_j.pk = fact.fk_j`), fact-only, and dim_j-only.
    let mut dim_fk_globals: Vec<Option<usize>> = vec![None; dcount];
    let mut fact_preds: Vec<TypedExpr> = Vec::new();
    let mut dim_preds: Vec<Vec<TypedExpr>> = vec![Vec::new(); dcount];
    for &c in all_conjuncts {
        if has_subquery_or_volatile_or_fts(c) {
            return None;
        }
        let mut refs = Vec::new();
        collect_depth0_slots(c, &mut refs);
        let touches_fact = refs.iter().any(|&x| in_fact(x));
        let mut touched_dim: Option<usize> = None;
        for &r in &refs {
            if let Some(di) = dim_of_slot(r) {
                match touched_dim {
                    None => touched_dim = Some(di),
                    Some(prev) if prev == di => {}
                    Some(_) => return None, // dim-to-dim predicate
                }
            }
        }
        match (touches_fact, touched_dim) {
            (true, Some(di)) => {
                let (lhs_s, rhs_s) = match c {
                    TypedExpr::Cmp {
                        op: CmpOp::Eq,
                        lhs,
                        rhs,
                    } => match (lhs.as_ref(), rhs.as_ref()) {
                        (TypedExpr::Column(a), TypedExpr::Column(b))
                            if a.depth == 0 && b.depth == 0 && a.data_type == b.data_type =>
                        {
                            (a.slot.0, b.slot.0)
                        }
                        _ => return None,
                    },
                    _ => return None,
                };
                let fk = if lhs_s == dim_cands[di].pk_global && in_fact(rhs_s) {
                    rhs_s
                } else if rhs_s == dim_cands[di].pk_global && in_fact(lhs_s) {
                    lhs_s
                } else {
                    return None;
                };
                match dim_fk_globals[di] {
                    None => dim_fk_globals[di] = Some(fk),
                    Some(prev) if prev == fk => {}
                    Some(_) => return None,
                }
            }
            (false, Some(di)) => dim_preds[di].push(c.clone()),
            (_, None) => fact_preds.push(c.clone()),
        }
    }

    let mut fact_fk_globals: Vec<usize> = Vec::with_capacity(dcount);
    let mut fact_fk_locals: Vec<usize> = Vec::with_capacity(dcount);
    for (di, fk_opt) in dim_fk_globals.into_iter().enumerate() {
        let fk_global = fk_opt?;
        let fk_dt = s.input_scope.entries.get(fk_global)?.binding.data_type;
        if fk_dt != dim_cands[di].pk_dt {
            return None;
        }
        fact_fk_globals.push(fk_global);
        fact_fk_locals.push(fk_global - fact_base);
    }

    // Check GROUP BY: every group expr must depend only on dim slots (or `fact.fk_j`).
    let mut pk_group_positions: Vec<Vec<usize>> = vec![Vec::new(); dcount];
    for (gi, g) in ap.groups.iter().enumerate() {
        if has_subquery_or_volatile_or_fts(g) {
            return None;
        }
        if let TypedExpr::Column(b) = g
            && b.depth == 0
        {
            for di in 0..dcount {
                if b.slot.0 == dim_cands[di].pk_global || b.slot.0 == fact_fk_globals[di] {
                    pk_group_positions[di].push(gi);
                }
            }
        }
        let mut refs = Vec::new();
        collect_depth0_slots(g, &mut refs);
        if !refs
            .iter()
            .all(|&x| dim_of_slot(x).is_some() || fact_fk_globals.contains(&x))
        {
            return None;
        }
    }
    let all_pks_covered = pk_group_positions.iter().all(|v| !v.is_empty());

    // Check aggregates: every expression in every aggregate must reference only `fact` slots and
    // must not be a fallible aggregate (`STRING_AGG`/`ARRAY_AGG` or wide `Decimal(p > 18, s)`
    // `SUM`/`AVG`) that could fail on unmatched `fact` rows before joining dimensions.
    for agg in &ap.aggs {
        if !agg_refs_only_fact(agg, &in_fact) || !agg_is_stage1_safe(agg, all_pks_covered) {
            return None;
        }
    }

    // Build Stage-1 aggregates and optional Stage-2 algebraic combiners (including AVG -> (SUM, COUNT)).
    let (stage1_aggs, stage1_widen, narrow_sums, reagg) = if all_pks_covered {
        let remapped: Vec<PlanAgg> = ap.aggs.iter().map(|a| remap_agg(a, fact_base)).collect();
        let mut s1_widen: Vec<Option<DataType>> = Vec::with_capacity(ap.aggs.len());
        let mut narrow: Vec<Option<DataType>> = Vec::with_capacity(ap.aggs.len());
        for a in &ap.aggs {
            let widened = match a {
                PlanAgg::Std(AggFunc::Sum | AggFunc::SumDistinct, Some(arg), _, _) => {
                    arg.data_type().and_then(DataType::pre_agg_widened_sum_type)
                }
                _ => None,
            };
            narrow.push(widened.map(|_| a.data_type()));
            s1_widen.push(widened);
        }
        (remapped, s1_widen, narrow, None)
    } else {
        let mut s1: Vec<PlanAgg> = Vec::with_capacity(ap.aggs.len());
        let mut s1_widen: Vec<Option<DataType>> = Vec::with_capacity(ap.aggs.len());
        let mut s2: Vec<Stage2Agg> = Vec::with_capacity(ap.aggs.len());
        for agg in &ap.aggs {
            match agg {
                PlanAgg::Std(AggFunc::Avg, Some(arg), flt, obs) if obs.is_empty() => {
                    let input_type = arg.data_type();
                    let shifted_arg = shift_slots(arg.clone(), fact_base);
                    let shifted_flt = flt.clone().map(|e| shift_slots(e, fact_base));
                    // Accumulate integer and narrow-decimal inputs natively in `i128` and widen
                    // at Stage-1 finalization to `Decimal(38, s)`, avoiding per-row casting while
                    // preventing premature `i64` or 18-digit decimal overflow.
                    let widened = input_type.and_then(DataType::pre_agg_widened_sum_type);
                    let sum_col = s1.len();
                    s1.push(PlanAgg::Std(
                        AggFunc::Sum,
                        Some(shifted_arg.clone()),
                        shifted_flt.clone(),
                        Vec::new(),
                    ));
                    s1_widen.push(widened);
                    let count_col = s1.len();
                    s1.push(PlanAgg::Std(
                        AggFunc::Count,
                        Some(shifted_arg),
                        shifted_flt,
                        Vec::new(),
                    ));
                    s1_widen.push(None);
                    s2.push(Stage2Agg::Avg {
                        sum_col,
                        count_col,
                        input_type,
                    });
                }
                PlanAgg::Std(AggFunc::Sum, Some(arg), _, obs)
                    if obs.is_empty()
                        && arg
                            .data_type()
                            .and_then(DataType::pre_agg_widened_sum_type)
                            .is_some() =>
                {
                    let widened = arg.data_type().and_then(DataType::pre_agg_widened_sum_type);
                    let stage1_col = s1.len();
                    s1.push(remap_agg(agg, fact_base));
                    s1_widen.push(widened);
                    s2.push(Stage2Agg::SumWidened {
                        stage1_col,
                        target: agg.data_type(),
                    });
                }
                other => {
                    let combiner = stage2_combiner(other)?;
                    let stage1_col = s1.len();
                    s1.push(remap_agg(other, fact_base));
                    s1_widen.push(None);
                    s2.push(Stage2Agg::Combine {
                        func: combiner,
                        stage1_col,
                    });
                }
            }
        }
        (s1, s1_widen, Vec::new(), Some(s2))
    };

    // Collect needed columns per dimension (always placing `pk_col` at local slot 0).
    let mut dim_cols: Vec<Vec<ColumnId>> = dim_cands.iter().map(|d| vec![d.pk_col]).collect();
    let register_dim_col = |cols: &mut Vec<ColumnId>, col: ColumnId| -> usize {
        cols.iter().position(|c| *c == col).unwrap_or_else(|| {
            cols.push(col);
            cols.len() - 1
        })
    };

    // Pass 1: register columns referenced by each dimension's filter and by `ap.groups`.
    let mut dim_filters: Vec<Option<TypedExpr>> = Vec::with_capacity(dcount);
    for (di, preds) in dim_preds.into_iter().enumerate() {
        if preds.is_empty() {
            dim_filters.push(None);
            continue;
        }
        let mut mapped = Vec::with_capacity(preds.len());
        for mut p in preds {
            let mut ok = true;
            remap_single_dim_in_place(
                &mut p,
                dim_cands[di].base,
                fact_fk_globals[di],
                &dim_cands[di].live,
                &mut |col| register_dim_col(&mut dim_cols[di], col),
                &mut ok,
            );
            if !ok {
                return None;
            }
            mapped.push(p);
        }
        dim_filters.push(combine_and(mapped));
    }

    // Register any additional dimension columns referenced in `ap.groups`.
    for g in &ap.groups {
        let mut refs = Vec::new();
        collect_depth0_slots(g, &mut refs);
        for slot in refs {
            if let Some(di) = dim_of_slot(slot) {
                let local = slot - dim_cands[di].base;
                let col = *dim_cands[di].live.get(local)?;
                register_dim_col(&mut dim_cols[di], col);
            }
        }
    }

    // Compute per-dimension offsets in the concatenated `[dim_0.cols..., dim_1.cols..., ...]` tuple.
    let mut dim_offsets: Vec<usize> = Vec::with_capacity(dcount);
    let mut off = 0usize;
    for cols in &dim_cols {
        dim_offsets.push(off);
        off += cols.len();
    }

    // Pass 2: remap `ap.groups` into the concatenated dimension tuple.
    let mut dim_groups: Vec<TypedExpr> = Vec::with_capacity(ap.groups.len());
    for g in &ap.groups {
        let mut out = g.clone();
        let mut ok = true;
        remap_star_group_in_place(
            &mut out,
            &dim_cands,
            &fact_fk_globals,
            &dim_cols,
            &dim_offsets,
            &mut ok,
        );
        if !ok {
            return None;
        }
        dim_groups.push(out);
    }

    // Build Stage-1 `BoundSelect` over `fact` alone.
    let mut fact_filter_preds: Vec<TypedExpr> = fact_preds
        .into_iter()
        .map(|p| shift_slots(p, fact_base))
        .collect();
    let mut fact_fk_exprs: Vec<TypedExpr> = Vec::with_capacity(dcount);
    let mut non_null_added: Vec<usize> = Vec::new();
    for di in 0..dcount {
        let fk_local = fact_fk_locals[di];
        let fk_dt = dim_cands[di].pk_dt;
        let fk_expr = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(fk_local),
            depth: 0,
            data_type: fk_dt,
        });
        let fk_nullable = match fact_from {
            BoundFrom::Table { def, .. } => def
                .live_columns()
                .nth(fk_local)
                .is_none_or(|(_, c)| c.nullable),
            _ => true,
        };
        if fk_nullable && !non_null_added.contains(&fk_local) {
            non_null_added.push(fk_local);
            fact_filter_preds.push(TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(
                fk_expr.clone(),
            )))));
        }
        fact_fk_exprs.push(fk_expr);
    }
    let mut fact_scope = BindScope::new(ScopeId(0));
    fact_scope.entries = s.input_scope.entries[fact_base..fact_base + fact_w].to_vec();
    let fact_select = BoundSelect {
        input_scope: fact_scope,
        ctes: Vec::new(),
        distinct: false,
        distinct_on: Vec::new(),
        from: Some(fact_from.clone()),
        joins: Vec::new(),
        filter: combine_and(fact_filter_preds),
        group_by: Vec::new(),
        having: None,
        projections: Vec::new(),
        output_schema: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        fetch_with_ties: false,
        wildcard: false,
        unions: Vec::new(),
        outer_refs: Vec::new(),
        locking: Vec::new(),
    };
    let fact_agg = aggregate::plan_from_parts_with_widened(
        &fact_select,
        fact_fk_exprs,
        stage1_aggs,
        &stage1_widen,
    )?;
    let fact_table = match fact_from {
        BoundFrom::Table { table_id, .. } => Some(*table_id),
        _ => None,
    };

    let dims: Vec<DimJoin> = dim_cands
        .into_iter()
        .zip(fact_fk_locals)
        .zip(dim_cols)
        .zip(dim_filters)
        .map(|(((cand, fact_fk_local), cols), filter)| DimJoin {
            table: cand.table,
            def: Arc::clone(cand.def),
            pk_col: cand.pk_col,
            fact_fk_local,
            cols,
            filter,
        })
        .collect();

    // Check optional Top-N early stop (single-dimension, PK-preserving, constant LIMIT).
    let top_n = if dims.len() == 1 && reagg.is_none() {
        plan_top_n(s, ap, &pk_group_positions[0], &stage1_widen)
    } else {
        None
    };

    Some(PreAggJoin {
        fact_agg,
        fact_table,
        dims,
        dim_groups,
        out_types: out_types.to_vec(),
        top_n,
        reagg,
        narrow_sums,
    })
}

/// Whether `agg` cannot fail on unmatched `fact` rows during Stage-1 pre-aggregation (`ADR-0079`):
/// rejects `STRING_AGG`/`ARRAY_AGG` (string-cap or dimensionality errors on unmatched rows),
/// wide `Decimal(p > 18, s)` `SUM`/`SUM DISTINCT` (cannot widen past 38 digits in Stage 1), and
/// wide-decimal `AVG` when Stage-2 re-aggregation decomposes `AVG` into Stage-1 `SUM` + `COUNT`.
fn agg_is_stage1_safe(agg: &PlanAgg, all_pks_covered: bool) -> bool {
    match agg {
        PlanAgg::StringAgg { .. } | PlanAgg::JsonbObjectAgg { .. } | PlanAgg::OrderedSet { .. } => {
            false
        }
        PlanAgg::Std(
            AggFunc::StringAgg
            | AggFunc::StringAggDistinct
            | AggFunc::ArrayAgg
            | AggFunc::ArrayAggDistinct
            | AggFunc::JsonbAgg
            | AggFunc::JsonbAggDistinct
            | AggFunc::JsonbObjectAgg
            | AggFunc::StddevSamp
            | AggFunc::StddevSampDistinct
            | AggFunc::StddevPop
            | AggFunc::StddevPopDistinct
            | AggFunc::VarSamp
            | AggFunc::VarSampDistinct
            | AggFunc::VarPop
            | AggFunc::VarPopDistinct
            | AggFunc::PercentileCont
            | AggFunc::PercentileDisc,
            ..,
        ) => false,
        PlanAgg::Std(AggFunc::Sum | AggFunc::SumDistinct, Some(arg), _, _)
            if arg.data_type().is_some_and(DataType::is_wide_decimal) =>
        {
            false
        }
        PlanAgg::Std(AggFunc::Avg, Some(arg), _, _)
            if !all_pks_covered && arg.data_type().is_some_and(DataType::is_wide_decimal) =>
        {
            false
        }
        _ => true,
    }
}

/// Returns the Stage-2 algebraic combiner for a non-`DISTINCT`, unordered aggregate when Stage 1
/// pre-aggregates by `fact.fk` and Stage 2 re-aggregates by non-PK `dim` columns.
fn stage2_combiner(agg: &PlanAgg) -> Option<AggFunc> {
    match agg {
        PlanAgg::Std(AggFunc::Count, _, _, obs) if obs.is_empty() => Some(AggFunc::Sum),
        PlanAgg::Std(AggFunc::Sum, _, _, obs) if obs.is_empty() => Some(AggFunc::Sum),
        PlanAgg::Std(AggFunc::Min, _, _, obs) if obs.is_empty() => Some(AggFunc::Min),
        PlanAgg::Std(AggFunc::Max, _, _, obs) if obs.is_empty() => Some(AggFunc::Max),
        PlanAgg::Std(AggFunc::BoolAnd, _, _, obs) if obs.is_empty() => Some(AggFunc::BoolAnd),
        PlanAgg::Std(AggFunc::BoolOr, _, _, obs) if obs.is_empty() => Some(AggFunc::BoolOr),
        _ => None,
    }
}

fn plan_top_n(
    s: &BoundSelect,
    ap: &AggregatePlan,
    pk_group_positions: &[usize],
    stage1_widen: &[Option<DataType>],
) -> Option<TopNPlan> {
    let limit = s.limit?;
    if s.distinct
        || !s.distinct_on.is_empty()
        || s.fetch_with_ties
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || ap.order_by.is_empty()
    {
        return None;
    }
    let keep = super::top_n_keep_bound(s.offset, limit);
    let gcount = ap.groups.len();
    let map_stage1_slot = |slot: usize| -> Option<usize> {
        if pk_group_positions.contains(&slot) {
            Some(0)
        } else if slot >= gcount {
            Some(1 + (slot - gcount))
        } else {
            None
        }
    };
    let remap_stage1 = |e: &TypedExpr| -> Option<TypedExpr> {
        if has_subquery_or_volatile_or_fts(e) {
            return None;
        }
        let mut out = e.clone();
        let mut ok = true;
        remap_slots_checked(&mut out, &map_stage1_slot, &mut ok);
        if !ok || !expr_is_stage1_infallible(&out) || !expr_safe_on_widened_sum(&out, stage1_widen)
        {
            return None;
        }
        Some(out)
    };
    let pre_having = match &ap.having {
        Some(h) => Some(remap_stage1(h)?),
        None => None,
    };
    let mut order_exprs = Vec::with_capacity(ap.order_by.len());
    for o in &ap.order_by {
        let expr = match &o.target {
            BoundOrderTarget::OutputSlot(slot) => &ap.items.get(slot.0)?.1,
            BoundOrderTarget::Expr(e) => e,
        };
        order_exprs.push((remap_stage1(expr)?, o.order));
    }
    Some(TopNPlan {
        keep,
        pre_having,
        order_exprs,
    })
}

/// Whether `e` (in Stage-1 slot space `[0 = fk, 1.. = aggs]`) produces identical results when
/// widened `SUM` columns carry `Decimal(38, s)` instead of `Int64` / `Decimal(18, s)`.
fn expr_safe_on_widened_sum(e: &TypedExpr, stage1_widen: &[Option<DataType>]) -> bool {
    let is_widened = |slot: usize| -> bool {
        slot > 0 && stage1_widen.get(slot - 1).is_some_and(Option::is_some)
    };
    let mut refs_widened = false;
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
            && is_widened(b.slot.0)
        {
            refs_widened = true;
        }
    });
    if !refs_widened {
        return true;
    }
    match e {
        TypedExpr::Column(_) | TypedExpr::Literal(_, _) | TypedExpr::Param { .. } => true,
        TypedExpr::IsNull(x) | TypedExpr::Not(x) => expr_safe_on_widened_sum(x, stage1_widen),
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) | TypedExpr::Cmp { lhs: a, rhs: b, .. } => {
            expr_safe_on_widened_sum(a, stage1_widen) && expr_safe_on_widened_sum(b, stage1_widen)
        }
        _ => false,
    }
}

pub(super) fn from_width(from: &BoundFrom) -> Option<usize> {
    match from {
        BoundFrom::Table { def, .. } => Some(def.live_columns().count()),
        BoundFrom::Subquery { columns, .. } | BoundFrom::CteRef { columns, .. } => {
            Some(columns.len())
        }
        BoundFrom::TableFunc { .. } | BoundFrom::Virtual { .. } => None,
    }
}

pub(super) fn split_and<'e>(e: &'e TypedExpr, out: &mut Vec<&'e TypedExpr>) {
    if let TypedExpr::And(a, b) = e {
        split_and(a, out);
        split_and(b, out);
    } else {
        out.push(e);
    }
}

fn combine_and(items: Vec<TypedExpr>) -> Option<TypedExpr> {
    items
        .into_iter()
        .reduce(|a, b| TypedExpr::And(Box::new(a), Box::new(b)))
}

fn collect_depth0_slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

fn has_subquery_or_volatile_or_fts(e: &TypedExpr) -> bool {
    let mut bad = false;
    walk(e, |n| match n {
        TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::InitPlan { .. }
        | TypedExpr::InitIn { .. }
        | TypedExpr::InitRowIn { .. }
        | TypedExpr::Window { .. } => bad = true,
        TypedExpr::Func { name, .. }
            if crate::fts::is_fts(name) || rizzdb_sql::is_volatile_func(name) =>
        {
            bad = true;
        }
        _ => {}
    });
    bad
}

/// Whether `e` cannot fail at runtime on unmatched `fact` rows when evaluated in Stage 1 before
/// joining dimensions.
fn expr_is_stage1_infallible(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Column(_) | TypedExpr::Literal(_, _) | TypedExpr::Param { .. } => true,
        TypedExpr::IsNull(x) | TypedExpr::Not(x) | TypedExpr::InSet { expr: x, .. } => {
            expr_is_stage1_infallible(x)
        }
        TypedExpr::And(a, b)
        | TypedExpr::Or(a, b)
        | TypedExpr::Cmp { lhs: a, rhs: b, .. }
        | TypedExpr::Like {
            expr: a,
            pattern: b,
            ..
        } => expr_is_stage1_infallible(a) && expr_is_stage1_infallible(b),
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(expr_is_stage1_infallible)
                && branches
                    .iter()
                    .all(|(w, t)| expr_is_stage1_infallible(w) && expr_is_stage1_infallible(t))
                && else_expr.as_deref().is_none_or(expr_is_stage1_infallible)
        }
        TypedExpr::Cast { expr, target } => {
            expr_is_stage1_infallible(expr) && is_infallible_cast(expr.data_type(), target)
        }
        TypedExpr::Neg { expr, ty } => {
            expr_is_stage1_infallible(expr)
                && matches!(
                    ty.as_data_type(),
                    Some(DataType::Float32 | DataType::Float64)
                )
        }
        TypedExpr::Func { name, args, .. }
            if name.eq_ignore_ascii_case("COALESCE") || name.eq_ignore_ascii_case("NULLIF") =>
        {
            args.iter().all(expr_is_stage1_infallible)
        }
        _ => false,
    }
}

fn is_infallible_cast(src: Option<DataType>, target: &CastTarget) -> bool {
    let CastTarget::Scalar {
        data_type: dst,
        bound: None,
    } = target
    else {
        return false;
    };
    src.is_some_and(|s| s == *dst || s.is_lossless_cast_to(*dst))
}

fn agg_refs_only_fact(agg: &PlanAgg, in_fact: &dyn Fn(usize) -> bool) -> bool {
    let check = |e: &TypedExpr| -> bool {
        if has_subquery_or_volatile_or_fts(e) || !expr_is_stage1_infallible(e) {
            return false;
        }
        let mut refs = Vec::new();
        collect_depth0_slots(e, &mut refs);
        refs.iter().all(|&x| in_fact(x))
    };
    match agg {
        PlanAgg::Std(_, arg, flt, obs) => {
            arg.as_ref().is_none_or(check)
                && flt.as_ref().is_none_or(check)
                && obs.iter().all(|o| check(&o.expr))
        }
        PlanAgg::StringAgg {
            expr,
            delim,
            filter,
            order_by,
            ..
        } => {
            check(expr)
                && check(delim)
                && filter.as_ref().is_none_or(check)
                && order_by.iter().all(|o| check(&o.expr))
        }
        PlanAgg::JsonbObjectAgg {
            key,
            val,
            filter,
            order_by,
        } => {
            check(key)
                && check(val)
                && filter.as_ref().is_none_or(check)
                && order_by.iter().all(|o| check(&o.expr))
        }
        PlanAgg::OrderedSet {
            fraction,
            order_expr,
            filter,
            ..
        } => check(fraction) && check(order_expr) && filter.as_ref().is_none_or(check),
    }
}

fn shift_slots(mut e: TypedExpr, base: usize) -> TypedExpr {
    shift_in_place(&mut e, base);
    e
}

fn shift_in_place(e: &mut TypedExpr, base: usize) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        b.slot = SlotId(b.slot.0 - base);
    }
    e.for_each_child_mut(|c| shift_in_place(c, base));
}

fn remap_agg(agg: &PlanAgg, fact_base: usize) -> PlanAgg {
    match agg {
        PlanAgg::Std(func, arg, flt, obs) => PlanAgg::Std(
            *func,
            arg.clone().map(|e| shift_slots(e, fact_base)),
            flt.clone().map(|e| shift_slots(e, fact_base)),
            obs.iter()
                .map(|o| rizzdb_sql::BoundWindowOrder {
                    expr: shift_slots(o.expr.clone(), fact_base),
                    order: o.order,
                })
                .collect(),
        ),
        PlanAgg::StringAgg {
            expr,
            delim,
            distinct,
            filter,
            order_by,
        } => PlanAgg::StringAgg {
            expr: shift_slots(expr.clone(), fact_base),
            delim: shift_slots(delim.clone(), fact_base),
            distinct: *distinct,
            filter: filter.clone().map(|e| shift_slots(e, fact_base)),
            order_by: order_by
                .iter()
                .map(|o| rizzdb_sql::BoundWindowOrder {
                    expr: shift_slots(o.expr.clone(), fact_base),
                    order: o.order,
                })
                .collect(),
        },
        PlanAgg::JsonbObjectAgg {
            key,
            val,
            filter,
            order_by,
        } => PlanAgg::JsonbObjectAgg {
            key: shift_slots(key.clone(), fact_base),
            val: shift_slots(val.clone(), fact_base),
            filter: filter.clone().map(|e| shift_slots(e, fact_base)),
            order_by: order_by
                .iter()
                .map(|o| rizzdb_sql::BoundWindowOrder {
                    expr: shift_slots(o.expr.clone(), fact_base),
                    order: o.order,
                })
                .collect(),
        },
        PlanAgg::OrderedSet {
            func,
            fraction,
            order_expr,
            order,
            filter,
        } => PlanAgg::OrderedSet {
            func: *func,
            fraction: shift_slots(fraction.clone(), fact_base),
            order_expr: shift_slots(order_expr.clone(), fact_base),
            order: *order,
            filter: filter.clone().map(|e| shift_slots(e, fact_base)),
        },
    }
}

fn remap_single_dim_in_place(
    e: &mut TypedExpr,
    dim_base: usize,
    fact_fk_global: usize,
    dim_live: &[ColumnId],
    dim_col_pos: &mut dyn FnMut(ColumnId) -> usize,
    ok: &mut bool,
) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        if b.slot.0 == fact_fk_global {
            b.slot = SlotId(0);
        } else if let Some(local) = b.slot.0.checked_sub(dim_base)
            && let Some(&col) = dim_live.get(local)
        {
            b.slot = SlotId(dim_col_pos(col));
        } else {
            *ok = false;
        }
    }
    e.for_each_child_mut(|c| {
        remap_single_dim_in_place(c, dim_base, fact_fk_global, dim_live, dim_col_pos, ok);
    });
}

fn remap_star_group_in_place(
    e: &mut TypedExpr,
    dim_cands: &[DimCand<'_>],
    fact_fk_globals: &[usize],
    dim_cols: &[Vec<ColumnId>],
    dim_offsets: &[usize],
    ok: &mut bool,
) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        let s = b.slot.0;
        if let Some(di) = fact_fk_globals.iter().position(|&fk| fk == s) {
            b.slot = SlotId(dim_offsets[di]);
        } else if let Some(di) = dim_cands
            .iter()
            .position(|d| s >= d.base && s < d.base + d.width)
            && let Some(&col) = dim_cands[di].live.get(s - dim_cands[di].base)
            && let Some(pos) = dim_cols[di].iter().position(|&c| c == col)
        {
            b.slot = SlotId(dim_offsets[di] + pos);
        } else {
            *ok = false;
        }
    }
    e.for_each_child_mut(|c| {
        remap_star_group_in_place(c, dim_cands, fact_fk_globals, dim_cols, dim_offsets, ok);
    });
}

fn remap_slots_checked(e: &mut TypedExpr, map: &dyn Fn(usize) -> Option<usize>, ok: &mut bool) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        match map(b.slot.0) {
            Some(pos) => b.slot = SlotId(pos),
            None => *ok = false,
        }
    }
    e.for_each_child_mut(|c| remap_slots_checked(c, map, ok));
}
