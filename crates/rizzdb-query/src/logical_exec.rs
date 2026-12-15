//! Execution of a single-table [`LogicalPlan`] tree: `Filter`, `Project`, `Aggregate`,
//! `Sort` and `Limit` over a `TableScan`, the scan delegated to the physical planner
//! (`plan_bound` + `run`) so it keeps index and columnar pushdown. Joins run on the bound join
//! tree (ADR-0070).

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{Batch, Column, ColumnId, Result, ResultBatch, RowId};

use crate::exec::{Aggregator, emit, order_rows, run};
use crate::kernels::{Layout, select};
use crate::logical::{LogicalPlan, Schema};
use crate::plan::plan_bound;
use crate::reader::Reader;
use crate::rewrite::{combine_conjuncts, optimize};
use crate::{BoundQuery, Order, ResultSet};

/// Optimizes and executes a single-table [`LogicalPlan`].
pub fn execute_logical(reader: &impl Reader, plan: &LogicalPlan) -> Result<ResultSet> {
    let opt = optimize(plan.clone());
    crate::budget::check_cancel()?;
    eval_node(reader, &opt)
}

/// Charges `rs`, a materialized intermediate result, to the query memory pool.
fn charged(rs: ResultSet) -> Result<ResultSet> {
    for b in rs.batches() {
        crate::budget::charge_result(b);
    }
    crate::budget::check()?;
    Ok(rs)
}

fn eval_node(reader: &impl Reader, node: &LogicalPlan) -> Result<ResultSet> {
    // Time the node's own work as its phase (a child's phases are taken out of it).
    let _t = match node {
        LogicalPlan::Empty { .. } | LogicalPlan::TableScan { .. } => None,
        LogicalPlan::Filter { .. } | LogicalPlan::Project { .. } => {
            Some(profile::timer(Phase::FilterProject))
        }
        LogicalPlan::Aggregate { .. } => Some(profile::timer(Phase::Aggregate)),
        LogicalPlan::Sort { .. } | LogicalPlan::Limit { .. } => Some(profile::timer(Phase::Sort)),
    };
    match node {
        LogicalPlan::Empty { schema } => Ok(ResultSet::new(schema.clone(), Vec::new())),
        LogicalPlan::TableScan { .. } => {
            let physical = scan_plan(reader, node)?.expect("a table scan");
            run(reader, &physical)
        }
        LogicalPlan::Filter { predicate, input } => {
            let child = eval_node(reader, input)?;
            let schema = child.columns().to_vec();
            let needed: Vec<ColumnId> = (0..schema.len())
                .map(|i| ColumnId::new(u16::try_from(i).expect("columns fit in u16")))
                .collect();
            let layout = Layout(&needed);
            let positions: Vec<usize> = (0..schema.len()).collect();
            let mut out_batches = Vec::new();
            for rb in child.batches() {
                let batch = Batch {
                    row_ids: (0..rb.len() as u64).map(RowId::new).collect(),
                    columns: rb.columns().to_vec(),
                };
                let sel = select(Some(predicate), &batch, &layout)?;
                let len = batch.len();
                if let (Some(filtered), _) = emit(batch.columns, len, &positions, &sel) {
                    out_batches.push(filtered);
                }
            }
            Ok(ResultSet::new(schema, out_batches))
        }
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => {
            // If input is a TableScan, map table ColumnIds to its output positions.
            let pos_map = resolve_column_positions(input, columns);
            let child = eval_node(reader, input)?;
            let mut out_schema = schema.clone();
            for ((_, dt), &p) in out_schema.iter_mut().zip(&pos_map) {
                *dt = child.columns()[p].1;
            }
            let mut out_batches = Vec::new();
            for rb in child.batches() {
                if rb.is_empty() {
                    continue;
                }
                let cols: Vec<Column> = pos_map.iter().map(|&p| rb.columns()[p].clone()).collect();
                out_batches.push(ResultBatch::new(cols));
            }
            Ok(ResultSet::new(out_schema, out_batches))
        }
        LogicalPlan::Aggregate { .. } => eval_aggregate(reader, node, &[], None),
        LogicalPlan::Sort { keys, input } => {
            if matches!(input.as_ref(), LogicalPlan::Aggregate { .. }) {
                let _t = profile::timer(Phase::Aggregate);
                return eval_aggregate(reader, input, keys, None);
            }
            let child = eval_node(reader, input)?;
            sort_result_set(child, keys, None)
        }
        LogicalPlan::Limit { count, input } => {
            if let LogicalPlan::Sort {
                keys,
                input: sort_input,
            } = input.as_ref()
            {
                if matches!(sort_input.as_ref(), LogicalPlan::Aggregate { .. }) {
                    let _t = profile::timer(Phase::Aggregate);
                    return eval_aggregate(reader, sort_input, keys, Some(*count));
                }
                let child = eval_node(reader, sort_input)?;
                return sort_result_set(child, keys, Some(*count));
            }
            let child = eval_node(reader, input)?;
            let schema = child.columns().to_vec();
            let mut remaining = *count;
            let mut out = Vec::new();
            for rb in child.batches() {
                if remaining == 0 {
                    break;
                }
                if rb.len() <= remaining {
                    remaining -= rb.len();
                    out.push(rb.clone());
                } else {
                    let sel: Vec<usize> = (0..remaining).collect();
                    let positions: Vec<usize> = (0..schema.len()).collect();
                    if let (Some(sliced), _) =
                        emit(rb.columns().to_vec(), rb.len(), &positions, &sel)
                    {
                        out.push(sliced);
                    }
                    remaining = 0;
                }
            }
            Ok(ResultSet::new(schema, out))
        }
    }
}

/// The physical plan of a `TableScan` node (`None` for any other node).
fn scan_plan(reader: &impl Reader, node: &LogicalPlan) -> Result<Option<crate::plan::Plan>> {
    let LogicalPlan::TableScan {
        table,
        def,
        projection,
        filters,
        force,
    } = node
    else {
        return Ok(None);
    };
    let select_cols: Vec<ColumnId> = match projection {
        Some(cols) if !cols.is_empty() => cols.clone(),
        Some(_) => def.live_columns().take(1).map(|(c, _)| c).collect(),
        None => def.live_columns().map(|(c, _)| c).collect(),
    };
    let output: Schema = select_cols
        .iter()
        .map(|c| {
            let col = &def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let bound = BoundQuery {
        filter: combine_conjuncts(filters.clone()),
        select: select_cols,
        group_by: Vec::new(),
        aggs: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        output,
    };
    let physical = plan_bound(reader, *table, def.clone(), bound, *force)?;
    Ok(Some(physical))
}

/// Resolves a `ColumnId` to its positional index in `input.schema()`.
///
/// When `input` is a `TableScan` with a `projection` (or dropped columns), `ColumnId` is a
/// table column ID, so we locate it in the scan's output column list. Above any other node
/// (`Project`, `Aggregate`, `Join`, etc.), `ColumnId::index()` is already the positional index.
fn resolve_one_position(input: &LogicalPlan, c: ColumnId) -> usize {
    match input {
        LogicalPlan::TableScan {
            def, projection, ..
        } => match projection {
            Some(cols) => cols
                .iter()
                .position(|x| *x == c)
                .expect("projected column present in TableScan"),
            None => def
                .live_columns()
                .position(|(id, _)| id == c)
                .expect("live column present in TableScan"),
        },
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => resolve_one_position(input, c),
        _ => c.index(),
    }
}

fn resolve_column_positions(input: &LogicalPlan, cols: &[ColumnId]) -> Vec<usize> {
    cols.iter()
        .map(|c| resolve_one_position(input, *c))
        .collect()
}

/// An `Aggregate` node's groups, in the order of `order_by` (positions of its output; ties
/// and no keys: group-key order) and at most `limit` of them: the aggregate orders its own
/// groups, the first `limit` by selection, so a sort node above it has nothing to do.
fn eval_aggregate(
    reader: &impl Reader,
    node: &LogicalPlan,
    order_by: &[(usize, Order)],
    limit: Option<usize>,
) -> Result<ResultSet> {
    let LogicalPlan::Aggregate {
        group_by,
        aggs,
        schema,
        input,
    } = node
    else {
        unreachable!("an aggregate node")
    };
    let col_pos = |c: ColumnId| resolve_one_position(input, c);
    let mapped_group = group_by
        .iter()
        .map(|c| ColumnId::new(u16::try_from(col_pos(*c)).expect("fits in u16")))
        .collect();
    let mapped_aggs = aggs
        .iter()
        .map(|a| crate::BoundAgg {
            func: a.func,
            column: a
                .column
                .map(|c| ColumnId::new(u16::try_from(col_pos(c)).expect("fits in u16"))),
            input: a.input,
        })
        .collect();
    let width = input.schema().len();
    let bound = BoundQuery {
        filter: None,
        select: Vec::new(),
        group_by: mapped_group,
        aggs: mapped_aggs,
        order_by: order_by.to_vec(),
        limit,
        output: schema.clone(),
    };
    let needed: Vec<ColumnId> = (0..width)
        .map(|i| ColumnId::new(u16::try_from(i).expect("fits in u16")))
        .collect();
    let layout = Layout(&needed);
    let ctx_agg = crate::budget::ExecCtx::current();
    let mem_agg = rizzdb_exec::meter::Meter::new(&ctx_agg);
    let mut agg = Aggregator::new(&bound, &mem_agg);
    let mut fold = |columns: Vec<Column>, len: usize| -> Result<()> {
        if len > 0 {
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, len as u64);
            let batch = Batch {
                row_ids: (0..len as u64).map(RowId::new).collect(),
                columns,
            };
            agg.fold_all(&layout, &batch);
        }
        crate::budget::check()
    };
    let child = charged(eval_node(reader, input)?)?;
    for rb in child.batches() {
        fold(rb.columns().to_vec(), rb.len())?;
    }
    let (out, _) = agg.finish()?;
    let mut out_schema = schema.clone();
    if let Some(first) = out.as_ref() {
        for ((_, dt), col) in out_schema.iter_mut().zip(first.columns()) {
            *dt = col.data_type();
        }
    }
    Ok(ResultSet::new(out_schema, out.into_iter().collect()))
}

/// Consolidates batches of `rs`, sorts by `keys`, optionally truncates to `limit`.
fn sort_result_set(
    rs: ResultSet,
    keys: &[(usize, Order)],
    limit: Option<usize>,
) -> Result<ResultSet> {
    let _t = profile::timer(Phase::Sort);
    profile::count(Counter::SortRows, rs.row_count() as u64);
    let schema = rs.columns().to_vec();
    let total = rs.row_count();
    if total == 0 || limit == Some(0) {
        return Ok(ResultSet::new(schema, Vec::new()));
    }
    let mut sort_guard = crate::budget::BudgetGuard::new();
    if crate::budget::metered() {
        let mut bytes = total * std::mem::size_of::<usize>();
        for rb in rs.batches() {
            bytes += crate::budget::columns_bytes(rb.columns(), rb.len());
        }
        sort_guard.reserve(bytes)?;
    } else {
        crate::budget::check_cancel()?;
    }
    let mut columns: Vec<Column> = schema
        .iter()
        .map(|(_, dt)| Column::with_capacity(*dt, total))
        .collect();
    for rb in rs.batches() {
        crate::budget::check_cancel()?;
        for (dst, src) in columns.iter_mut().zip(rb.columns()) {
            dst.append(src, 0..rb.len());
        }
    }
    let sel: Vec<usize> = (0..total).collect();
    let order = {
        let refs: Vec<&Column> = columns.iter().collect();
        match limit {
            // The first `n` rows of the order by selection; ties keep their order, as the
            // stable sort keeps them.
            Some(n) if n < total && !keys.is_empty() => {
                crate::exec::top_rows_by(&refs, keys, sel, n, Ord::cmp)
            }
            _ => {
                let mut order = order_rows(&refs, keys, sel);
                if let Some(n) = limit {
                    order.truncate(n);
                }
                order
            }
        }
    };
    let positions: Vec<usize> = (0..columns.len()).collect();
    let (out, _) = emit(columns, total, &positions, &order);
    drop(sort_guard);
    Ok(ResultSet::new(schema, out.into_iter().collect()))
}
