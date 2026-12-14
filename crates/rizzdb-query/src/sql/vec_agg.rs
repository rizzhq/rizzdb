//! Aggregate execution over a bound [`AggregatePlan`] (`ADR-0069`): grouping keys and aggregate
//! arguments are compiled once against the scan's batches and folded per batch, and the output
//! expressions run over the aggregate rows `[groups..., aggs...]`.

use std::collections::HashMap;

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{Batch, Column, ColumnId, DataType, Error, Result, ResultBatch, RowId, Value};
use rizzdb_sql::{
    AggregatePlan, BindMode, BoundOrderTarget, BoundSelect, ColRef, PlanAgg, TypedExpr,
};

use super::expr_eval::{
    ExprAggState, SqlSetValue, apply_post_ops_with_keys, eval_typed_expr, invalid,
    resolve_col_in_meta, rows_to_result_set, validate_distinct_order_by,
};
use super::parser::{SelectItem, SelectStmt, SqlExpr};
use super::vec_expr::{CompiledExpr, compile_expr, compile_typed_expr, eval_column, filter_batch};
use crate::ResultSet;
use crate::aggregate::Aggregator;
use crate::ast::{BoundAgg, BoundQuery};
use crate::kernels::Layout;
use crate::reader::Reader;

/// The scan input of an aggregate: the plain statement it streams, the post-scan `WHERE`
/// remainder, and the qualifier of each scanned column.
pub(super) struct AggInput<'a> {
    pub(super) base_stmt: &'a SelectStmt,
    pub(super) post_filter: Option<&'a SqlExpr>,
    pub(super) col_qualifiers: &'a [String],
}

fn bind_plan(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<(BoundSelect, AggregatePlan)>> {
    let bound = rizzdb_sql::bind_and_coerce_select(
        &crate::reader::ReaderCatalog(reader),
        select,
        BindMode::Strict,
        &mut [],
    )?;
    if !bound.unions.is_empty() {
        return Ok(None);
    }
    let plan = AggregatePlan::from_bound(&bound)?;
    Ok(Some((bound, plan)))
}

/// Runs a grouped `SELECT` whose keys are columns and whose aggregates read columns as one plain
/// aggregate statement (the planner's own aggregation, index and key-range reads included), then
/// the plan's output expressions over its rows. `Ok(None)` when the plan reads expressions, or
/// `SUM` overflows `Int64` (the fold widens it).
pub(super) fn exec_aggregate_native(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<Option<ResultSet>> {
    let Some((bound, plan)) = bind_plan(reader, select)? else {
        return Ok(None);
    };
    let col = |e: &TypedExpr| match e {
        TypedExpr::Column(b) if b.depth == 0 => bound.input_scope.col_ref_for_slot(b.slot),
        _ => None,
    };
    let mut items = Vec::new();
    let mut group_by = Vec::new();
    for g in &plan.groups {
        let Some(c) = col(g) else {
            return Ok(None);
        };
        group_by.push(SqlExpr::Column(c.clone()));
        items.push(SelectItem::Column {
            col: c,
            alias: None,
        });
    }
    for a in &plan.aggs {
        let PlanAgg::Std(func, arg) = a else {
            return Ok(None);
        };
        let col = match arg {
            None => None,
            Some(e) => match col(e) {
                Some(c) => Some(c),
                None => return Ok(None),
            },
        };
        items.push(SelectItem::Agg {
            func: *func,
            col,
            alias: None,
        });
    }
    if items.is_empty() {
        items.push(SelectItem::Agg {
            func: rizzdb_core::ast::AggFunc::Count,
            col: None,
            alias: None,
        });
    }
    let base = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by,
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let rows = match exec_plain(&base) {
        Ok(rs) => rs.to_rows(),
        Err(Error::NumericOverflow) => return Ok(None),
        Err(e) => return Err(e),
    };
    finish(select, &plan, rows).map(Some)
}

/// Runs a grouped `SELECT` from its bound [`AggregatePlan`]. `Ok(None)` when the statement does
/// not bind or an expression reads something other than the scanned columns (outer references,
/// unmaterialized subqueries).
pub(super) fn exec_aggregate(
    reader: &impl Reader,
    select: &SelectStmt,
    input: &AggInput<'_>,
) -> Result<Option<ResultSet>> {
    let Some((bound, plan)) = bind_plan(reader, select)? else {
        return Ok(None);
    };
    let Ok(scan) = super::PlainPlan::prepare(reader, input.base_stmt) else {
        return Ok(None);
    };
    let base_schema = scan.schema();

    // Input scope slot -> scanned column.
    let slot_map: Vec<Option<usize>> = bound
        .input_scope
        .entries
        .iter()
        .map(|e| {
            let c = ColRef {
                table: e.qualifier.clone(),
                column: e.name.clone(),
            };
            resolve_col_in_meta(&c, &base_schema, input.col_qualifiers).ok()
        })
        .collect();
    let compile_input = |e: &TypedExpr| -> Option<CompiledExpr> {
        let mut e = e.clone();
        remap_slots(&mut e, &slot_map)?;
        compile_typed_expr(&e)
    };
    let filter = match input.post_filter {
        Some(pf) => match compile_expr(pf, &base_schema, input.col_qualifiers) {
            Some(c) if c.data_type() == DataType::Bool => Some(c),
            _ => return Ok(None),
        },
        None => None,
    };
    let Some(groups) = plan
        .groups
        .iter()
        .map(compile_input)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let mut args: Vec<(Option<CompiledExpr>, Option<CompiledExpr>)> = Vec::new();
    for a in &plan.aggs {
        args.push(match a {
            PlanAgg::Std(_, None) => (None, None),
            PlanAgg::Std(_, Some(e)) => match compile_input(e) {
                Some(c) => (Some(c), None),
                None => return Ok(None),
            },
            PlanAgg::StringAgg { expr, delim, .. } => {
                match (compile_input(expr), compile_input(delim)) {
                    (Some(e), Some(d)) => (Some(e), Some(d)),
                    _ => return Ok(None),
                }
            }
        });
    }
    if !output_reads_agg_row(&plan) {
        return Ok(None);
    }
    let fold = Fold {
        filter: filter.as_ref(),
        groups: &groups,
        args: &args,
        plan: &plan,
    };
    let again = || Ok(super::PlainPlan::prepare(reader, input.base_stmt).ok());
    run_fold(reader, select, &fold, scan, &again)
}

/// Whether the plan's output, `HAVING` and order keys read only the aggregate row.
fn output_reads_agg_row(plan: &AggregatePlan) -> bool {
    plan.items.iter().all(|(_, e)| reads_agg_row(e))
        && plan.having.as_ref().is_none_or(reads_agg_row)
        && plan.order_by.iter().all(|o| match &o.target {
            BoundOrderTarget::OutputSlot(_) => true,
            BoundOrderTarget::Expr(e) => reads_agg_row(e),
        })
}

/// Folds `scan` and finishes the statement. When `SUM` passes `Int64` in the columnar fold, it
/// folds again (`again`) with the widening accumulators.
fn run_fold(
    reader: &impl Reader,
    select: &SelectStmt,
    fold: &Fold<'_>,
    scan: super::PlainPlan,
    again: &dyn Fn() -> Result<Option<super::PlainPlan>>,
) -> Result<Option<ResultSet>> {
    let direct = direct_projection(fold.plan, select);
    let columnar = if fold.columnar_fits() {
        match fold.columnar(reader, scan, direct.as_ref()) {
            Ok(r) => Some(r),
            Err(Error::NumericOverflow) => None,
            Err(e) => return Err(e),
        }
    } else {
        fold.states(reader, scan).map(Folded::Rows).map(Some)?
    };
    let agg_rows = match columnar {
        Some(Folded::Direct(rs)) => return Ok(Some(rs)),
        Some(Folded::Rows(rows)) => rows,
        None => {
            let Some(scan) = again()? else {
                return Ok(None);
            };
            fold.states(reader, scan)?
        }
    };
    finish(select, fold.plan, agg_rows).map(Some)
}

/// The inputs a join aggregate reads (the group keys, then each aggregate's arguments) and
/// each aggregate's argument and delimiter among them.
#[allow(clippy::type_complexity)]
pub(super) fn join_aggregate_inputs(
    plan: &AggregatePlan,
) -> (Vec<TypedExpr>, Vec<(Option<usize>, Option<usize>)>) {
    let mut inputs: Vec<TypedExpr> = plan.groups.clone();
    let mut at = Vec::with_capacity(plan.aggs.len());
    for a in &plan.aggs {
        match a {
            PlanAgg::Std(_, None) => at.push((None, None)),
            PlanAgg::Std(_, Some(e)) => {
                at.push((Some(inputs.len()), None));
                inputs.push(e.clone());
            }
            PlanAgg::StringAgg { expr, delim, .. } => {
                at.push((Some(inputs.len()), Some(inputs.len() + 1)));
                inputs.push(expr.clone());
                inputs.push(delim.clone());
            }
        }
    }
    (inputs, at)
}

/// Runs a grouped `SELECT` over joined tables: the join tree produces the grouping keys and
/// aggregate arguments, and the fold reads them as columns. `None` when it does not plan as a
/// join tree.
pub(super) fn exec_join_aggregate(
    reader: &impl Reader,
    select: &SelectStmt,
    bound: &BoundSelect,
) -> Result<Option<ResultSet>> {
    let plan = AggregatePlan::from_bound(bound)?;
    if !output_reads_agg_row(&plan) {
        return Ok(None);
    }
    let (inputs, at) = join_aggregate_inputs(&plan);
    let Some(tree) = super::join_tree::JoinTree::plan(reader, bound, &inputs)? else {
        return Ok(None);
    };
    let types = tree.output_types();
    let col = |i: usize| {
        compile_typed_expr(&super::join_tree::column(i, types[i])).expect("a column compiles")
    };
    let groups: Vec<CompiledExpr> = (0..plan.groups.len()).map(col).collect();
    let args: Vec<(Option<CompiledExpr>, Option<CompiledExpr>)> =
        at.iter().map(|(a, d)| (a.map(col), d.map(col))).collect();
    let fold = Fold {
        filter: None,
        groups: &groups,
        args: &args,
        plan: &plan,
    };
    let again = || {
        Ok(super::join_tree::JoinTree::plan(reader, bound, &inputs)?
            .map(super::PlainPlan::from_tree))
    };
    run_fold(
        reader,
        select,
        &fold,
        super::PlainPlan::from_tree(tree),
        &again,
    )
}

/// Remaps depth-0 input slots to scanned column positions; `None` when one is not scanned.
fn remap_slots(e: &mut TypedExpr, map: &[Option<usize>]) -> Option<()> {
    if let TypedExpr::Column(b) = e {
        if b.depth == 0 {
            b.slot = rizzdb_sql::SlotId((*map.get(b.slot.0)?)?);
        }
        return Some(());
    }
    if !row_local(e) {
        return None;
    }
    let mut ok = Some(());
    e.for_each_child_mut(|c| {
        if ok.is_some() {
            ok = remap_slots(c, map);
        }
    });
    ok
}

/// Whether `e` can be computed from one row of its own scope (no subquery, parameter or
/// unresolved name at this node).
fn row_local(e: &TypedExpr) -> bool {
    !matches!(
        e,
        TypedExpr::Exists { .. }
            | TypedExpr::InSubquery { .. }
            | TypedExpr::ScalarSubquery { .. }
            | TypedExpr::ArraySubquery { .. }
            | TypedExpr::Param { .. }
            | TypedExpr::UnresolvedColumn(_)
            | TypedExpr::Agg { .. }
    )
}

fn reads_agg_row(e: &TypedExpr) -> bool {
    if let TypedExpr::Column(b) = e {
        return b.depth == 0;
    }
    if !row_local(e) {
        return false;
    }
    let mut ok = true;
    e.for_each_child(|c| ok &= reads_agg_row(c));
    ok
}

enum Folded {
    Direct(ResultSet),
    Rows(Vec<Vec<Value>>),
}

struct Fold<'a> {
    filter: Option<&'a CompiledExpr>,
    groups: &'a [CompiledExpr],
    args: &'a [(Option<CompiledExpr>, Option<CompiledExpr>)],
    plan: &'a AggregatePlan,
}

/// Items that are plain aggregate-row columns, with `ORDER BY` on output items only: the
/// columnar aggregator's batch is the result.
struct Direct {
    positions: Vec<usize>,
    limit: Option<usize>,
    order_by: Vec<(usize, rizzdb_core::ast::Order)>,
}

fn direct_projection(plan: &AggregatePlan, select: &SelectStmt) -> Option<Direct> {
    if plan.having.is_some() || select.distinct || select.offset.unwrap_or(0) > 0 {
        return None;
    }
    let positions = plan
        .items
        .iter()
        .map(|(_, e)| match e {
            TypedExpr::Column(b) => Some(b.slot.0),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let order_by = plan
        .order_by
        .iter()
        .map(|o| {
            let pos = match &o.target {
                BoundOrderTarget::OutputSlot(s) => *positions.get(s.0)?,
                BoundOrderTarget::Expr(TypedExpr::Column(b)) => b.slot.0,
                BoundOrderTarget::Expr(_) => return None,
            };
            Some((pos, o.order))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Direct {
        positions,
        limit: select.limit,
        order_by,
    })
}

impl Fold<'_> {
    fn filtered(&self, batch: ResultBatch) -> Result<Option<ResultBatch>> {
        let batch = match self.filter {
            Some(pf) => match filter_batch(batch, pf)? {
                Some(b) => b,
                None => return Ok(None),
            },
            None => batch,
        };
        Ok((!batch.is_empty()).then_some(batch))
    }

    /// Whether the columnar [`Aggregator`] covers every key and aggregate (not `STRING_AGG`,
    /// `GROUP BY` on Json, `SUM` over Text, ...).
    fn columnar_fits(&self) -> bool {
        self.groups.iter().all(|g| g.data_type() != DataType::Json)
            && self.groups.len() + self.args.len() <= usize::from(u16::MAX)
            && self
                .plan
                .aggs
                .iter()
                .zip(self.args)
                .all(|(a, (arg, _))| match (a, arg) {
                    (PlanAgg::Std(_, _), None) => true,
                    (PlanAgg::Std(func, _), Some(e)) => func.output_type(e.data_type()).is_some(),
                    (PlanAgg::StringAgg { .. }, _) => false,
                })
    }

    /// Folds through the columnar [`Aggregator`] (`columnar_fits`).
    fn columnar(
        &self,
        reader: &impl Reader,
        scan: super::PlainPlan,
        direct: Option<&Direct>,
    ) -> Result<Folded> {
        let id = |n: usize| ColumnId::new(u16::try_from(n).expect("checked by columnar_fits"));
        let mut exprs: Vec<&CompiledExpr> = Vec::new();
        let mut output: Vec<(String, DataType)> = Vec::new();
        let mut group_by = Vec::new();
        for (gi, g) in self.groups.iter().enumerate() {
            group_by.push(id(exprs.len()));
            exprs.push(g);
            output.push((format!("group_{gi}"), g.data_type()));
        }
        let mut aggs = Vec::new();
        for (ai, (a, (arg, _))) in self.plan.aggs.iter().zip(self.args).enumerate() {
            let PlanAgg::Std(func, _) = a else {
                unreachable!("checked by columnar_fits");
            };
            let (column, input, out) = match arg {
                None => (None, DataType::Int64, DataType::Int64),
                Some(e) => {
                    let out = func
                        .output_type(e.data_type())
                        .expect("checked by columnar_fits");
                    let column = id(exprs.len());
                    exprs.push(e);
                    (Some(column), e.data_type(), out)
                }
            };
            aggs.push(BoundAgg {
                func: *func,
                column,
                input,
            });
            output.push((format!("agg_{ai}"), out));
        }
        let (order_by, limit) = match direct {
            Some(d) => (d.order_by.clone(), d.limit),
            None => (Vec::new(), None),
        };
        let bound = BoundQuery {
            filter: None,
            select: Vec::new(),
            group_by,
            aggs,
            order_by,
            limit,
            output,
        };
        let needed: Vec<ColumnId> = (0..exprs.len()).map(id).collect();
        let layout = Layout(&needed);
        let mut agg = Aggregator::new(&bound);
        scan.stream(reader, |batch| {
            let Some(batch) = ({
                let _t = profile::timer(Phase::FilterProject);
                self.filtered(batch)?
            }) else {
                return Ok(());
            };
            let len = batch.len();
            let cols = {
                let _t = profile::timer(Phase::FilterProject);
                exprs
                    .iter()
                    .map(|e| eval_column(e, &batch))
                    .collect::<Result<Vec<_>>>()?
            };
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, len as u64);
            let synth = Batch {
                row_ids: (0..len as u64).map(RowId::new).collect(),
                columns: cols,
            };
            agg.fold_all(&layout, &synth);
            crate::budget::check()
        })?;
        let (finished, _) = {
            let _t = profile::timer(Phase::Aggregate);
            agg.finish()?
        };
        if let Some(d) = direct {
            return Ok(Folded::Direct(direct_result(d, self.plan, finished)));
        }
        let rows = match finished {
            None => Vec::new(),
            Some(rb) => (0..rb.len())
                .map(|i| rb.columns().iter().map(|c| c.get(i)).collect())
                .collect(),
        };
        Ok(Folded::Rows(rows))
    }

    /// Folds every row into the general accumulators.
    fn states(&self, reader: &impl Reader, scan: super::PlainPlan) -> Result<Vec<Vec<Value>>> {
        let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
        let metered = crate::budget::metered();
        let mut guard = crate::budget::BudgetGuard::new();
        let mut pending = 0usize;
        let n_aggs = self.plan.aggs.len();
        scan.stream(reader, |batch| {
            let Some(batch) = self.filtered(batch)? else {
                return Ok(());
            };
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, batch.len() as u64);
            let keys = self
                .groups
                .iter()
                .map(|e| eval_column(e, &batch))
                .collect::<Result<Vec<_>>>()?;
            let col =
                |e: &Option<CompiledExpr>| e.as_ref().map(|e| eval_column(e, &batch)).transpose();
            let args = self
                .args
                .iter()
                .map(|(a, d)| Ok((col(a)?, col(d)?)))
                .collect::<Result<Vec<_>>>()?;
            for i in 0..batch.len() {
                let mut key = Vec::with_capacity(keys.len());
                let mut key_set = Vec::with_capacity(keys.len());
                for k in &keys {
                    let v = k.get(i);
                    if matches!(v, Value::Json(_)) {
                        return Err(invalid("GROUP BY on Json"));
                    }
                    key_set.push(SqlSetValue(v.clone()));
                    key.push(v);
                }
                let gid = match group_map.get(&key_set) {
                    Some(&id) => id,
                    None => {
                        let id = groups.len();
                        if metered {
                            let kb: usize = key.iter().map(crate::budget::value_bytes).sum();
                            pending += crate::budget::GROUP_BYTES + kb * 2 + n_aggs * 64;
                            if pending >= 64 * 1024 {
                                guard.reserve(pending)?;
                                pending = 0;
                            }
                        }
                        group_map.insert(key_set, id);
                        let states = self.plan.aggs.iter().map(ExprAggState::for_plan).collect();
                        groups.push((key, states));
                        id
                    }
                };
                for (state, (a, d)) in groups[gid].1.iter_mut().zip(&args) {
                    match (a, d) {
                        (None, _) => state.push_star(),
                        (Some(a), None) => state.push(a.get(i))?,
                        (Some(a), Some(d)) => state.push_string_agg(a.get(i), d.get(i))?,
                    }
                }
            }
            crate::budget::check()
        })?;
        if metered && pending > 0 {
            guard.reserve(pending)?;
        }
        if groups.is_empty() && self.plan.groups.is_empty() {
            let states = self.plan.aggs.iter().map(ExprAggState::for_plan).collect();
            groups.push((Vec::new(), states));
        }
        groups
            .into_iter()
            .map(|(mut key, states)| {
                for s in states {
                    key.push(s.finish()?);
                }
                Ok(key)
            })
            .collect()
    }
}

fn direct_result(d: &Direct, plan: &AggregatePlan, finished: Option<ResultBatch>) -> ResultSet {
    let row_types = plan.row_types();
    let mut meta: Vec<(String, DataType)> = plan
        .items
        .iter()
        .zip(&d.positions)
        .map(|((name, _), &p)| (name.clone(), row_types[p]))
        .collect();
    let batches = match finished {
        None => Vec::new(),
        Some(rb) => {
            let src = rb.columns();
            let cols: Vec<Column> = d.positions.iter().map(|&p| src[p].clone()).collect();
            for ((_, dt), c) in meta.iter_mut().zip(&cols) {
                *dt = c.data_type();
            }
            vec![ResultBatch::new(cols)]
        }
    };
    ResultSet::new(meta, batches)
}

/// `HAVING`, output items, `ORDER BY` keys, `DISTINCT` and `LIMIT`/`OFFSET` over the aggregate
/// rows.
fn finish(
    select: &SelectStmt,
    plan: &AggregatePlan,
    agg_rows: Vec<Vec<Value>>,
) -> Result<ResultSet> {
    let _t = profile::timer(Phase::Aggregate);
    let mut meta: Vec<(String, DataType)> = plan
        .items
        .iter()
        .map(|(n, e)| (n.clone(), e.describe_data_type().unwrap_or(DataType::Int64)))
        .collect();
    let metered = crate::budget::metered();
    let mut pending = 0usize;
    let mut out_rows = Vec::new();
    let mut keys = Vec::new();
    for (i, row) in agg_rows.iter().enumerate() {
        if i & 0x3f == 0 {
            crate::budget::check_cancel()?;
        }
        if let Some(h) = &plan.having
            && !super::expr_eval::expect_bool_condition(eval_typed_expr(h, row, &[])?, "HAVING")?
        {
            continue;
        }
        let out: Vec<Value> = plan
            .items
            .iter()
            .map(|(_, e)| eval_typed_expr(e, row, &[]))
            .collect::<Result<_>>()?;
        if !plan.order_by.is_empty() {
            let key: Vec<Value> = plan
                .order_by
                .iter()
                .map(|o| match &o.target {
                    BoundOrderTarget::OutputSlot(s) => Ok(out[s.0].clone()),
                    BoundOrderTarget::Expr(e) => eval_typed_expr(e, row, &[]),
                })
                .collect::<Result<_>>()?;
            if metered {
                pending += key.iter().map(crate::budget::value_bytes).sum::<usize>();
            }
            keys.push(key);
        }
        if metered {
            pending += std::mem::size_of::<Vec<Value>>()
                + out.iter().map(crate::budget::value_bytes).sum::<usize>();
            if pending >= 64 * 1024 {
                crate::budget::charge_checked(pending)?;
                pending = 0;
            }
        }
        out_rows.push(out);
    }
    if metered && pending > 0 {
        crate::budget::charge_checked(pending)?;
    }
    validate_distinct_order_by(select, &meta)?;
    let order = !plan.order_by.is_empty();
    apply_post_ops_with_keys(
        &mut out_rows,
        order.then_some(keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, out_rows)
}
